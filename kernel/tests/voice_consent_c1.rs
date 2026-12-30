//! PHASE128 R128 D1-C1 synthetic-only consent harness tests S01-S18 (no mic/OS audio/ASR/sidecar wire/provider).
#[path = "support/voice_consent_c1.rs"] mod c1;
use c1::*;
use std::path::{Path, PathBuf};

fn boot(tag: u64, enabled: bool, generation: u64) -> SyntheticConsentCore {
    let mut c = SyntheticConsentCore::new_boot(SyntheticBootTag::harness(tag));
    if enabled { c.set_policy(true, generation).expect("enabled synthetic policy"); }
    c
}
fn route() -> SyntheticOpaqueId { SyntheticOpaqueId::harness(0x101) }
fn device() -> SyntheticOpaqueId { SyntheticOpaqueId::harness(0x202) }
fn sidecar() -> SyntheticOpaqueId { SyntheticOpaqueId::harness(0x303) }
fn new_gesture(c: &mut SyntheticConsentCore, ttl: u64) -> SyntheticTestGesture { c.harness_synthetic_gesture(SyntheticPurpose::LocalAsrVoiceQuery, SyntheticCaptureMode::PushToTalk, ttl) }
fn granted(c: &mut SyntheticConsentCore, ttl: u64) -> Result<SyntheticConsentReceipt, SyntheticDenyReason> {
    let policy = c.policy_snapshot(); let g = new_gesture(c, ttl);
    c.grant_synthetic(g, policy, route(), device(), sidecar(), SyntheticPurpose::LocalAsrVoiceQuery, SyntheticCaptureMode::PushToTalk, ttl)
}
fn ready(c: &mut SyntheticConsentCore, r: &SyntheticConsentReceipt) -> Result<(), SyntheticDenyReason> {
    c.mark_synthetic_sidecar_ready(r.session_id, r.receipt_digest, r.boot_tag, r.session_epoch)
}
fn active_core(tag: u64, ttl: u64) -> (SyntheticConsentCore, SyntheticConsentReceipt) {
    let mut c = boot(tag, true, 1); let r = granted(&mut c, ttl).expect("synthetic grant"); ready(&mut c, &r).expect("synthetic ready"); assert_eq!(c.status().projected, SyntheticConsentProjection::Active); (c, r)
}
fn src_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).expect("read kernel src") { let p = e.unwrap().path(); if p.is_dir() { src_files(&p, out); } else if p.extension().and_then(|s| s.to_str()) == Some("rs") { out.push(p); } }
}
fn assert_no_permit(c: &mut SyntheticConsentCore, sid: u64, now: u64) {
    assert!(c.authorize_synthetic_work(sid, now).is_err(), "denied state must not yield a synthetic work permit"); assert!(c.active_derived_synthetic_consent().is_none(), "no derived active capability");
}

#[test]
fn s01_s02_s04_s15_s16_test_only_boundary_policy_prerequisite_no_operator_grant_no_product_api() {
    let module_src = include_str!("support/voice_consent_c1.rs");
    for forbidden in ["std::fs", "std::net", "std::process", "std::env", "std::io", "serde", "Serialize", "Deserialize", "TcpStream", "UdpSocket", "OpenOptions", "std::time", "wasapi", "cpal", "HMAC", "hmac", "Subprocess", "Command"] {
        assert!(!module_src.contains(forbidden), "test-only synthetic core must not use {forbidden}");
    }
    for absent_fn in ["operator_grant", "operator_renew", "host_grant", "model_grant", "impl Clone for SyntheticWorkPermit", "impl Clone for SyntheticActiveConsent"] { assert!(!module_src.contains(absent_fn), "forbidden capability path {absent_fn}"); }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")); let mut files = Vec::new(); src_files(&root.join("src"), &mut files); assert!(files.len() > 20);
    for file in files { let text = std::fs::read_to_string(&file).unwrap(); for symbol in ["SyntheticConsentCore", "SyntheticTestGesture", "SyntheticConsentReceipt", "SyntheticConsentTermination", "SyntheticActiveConsent", "SyntheticWorkPermit", "voice_consent_c1"] { assert!(!text.contains(symbol), "default/all-features product source {} must not expose synthetic test type {symbol}", file.display()); } }
    let mut c = SyntheticConsentCore::new_boot(SyntheticBootTag::harness(1));
    let s0 = c.status(); assert!(s0.synthetic_only && !s0.real_user_consent); assert_eq!(s0.projected, SyntheticConsentProjection::NoConsent); assert!(!s0.policy_enabled); assert_eq!(s0.receipt_count, 0); assert_eq!(s0.termination_count, 0);
    assert!(c.active_derived_synthetic_consent().is_none()); assert!(c.authorize_synthetic_work(1, 0).is_err()); assert!(c.synthetic_work_create(1, 0, SyntheticWorkState::Pending).is_err());
    assert_eq!(granted(&mut c, 100).unwrap_err(), SyntheticDenyReason::PolicyDisabled); assert_eq!(c.receipt_count(), 0); assert_eq!(c.status().projected, SyntheticConsentProjection::NoConsent); assert!(c.active_derived_synthetic_consent().is_none());
    assert_eq!(c.set_policy(true, 1).unwrap(), SyntheticTransition::Unchanged); let s1 = c.status(); assert_eq!(s1.projected, SyntheticConsentProjection::NoConsent); assert_eq!(s1.receipt_count, 0); assert_eq!(s1.termination_count, 0); assert!(s1.policy_enabled); assert!(c.active_derived_synthetic_consent().is_none()); assert!(c.authorize_synthetic_work(1, 0).is_err()); assert!(c.synthetic_work_create(1, 0, SyntheticWorkState::Pending).is_err());
    let r = granted(&mut c, 100).unwrap(); assert_eq!(r.record_type, "voice_consent.synthetic_receipt.v1"); assert!(r.synthetic_only && !r.real_user_consent); assert_eq!(r.provenance, "synthetic_test_only"); assert_eq!(r.purpose, SyntheticPurpose::LocalAsrVoiceQuery); assert_eq!(c.receipt_count(), 1);
    let _ = c.synthetic_operator_disable(2).unwrap(); assert_eq!(c.receipt_count(), 1, "operator cannot add/clear a receipt"); assert_eq!(c.status().projected, SyntheticConsentProjection::Ended(SyntheticTerminationReason::OperatorPolicyDisabled));
    assert!(c.synthetic_operator_emergency_revoke(r.session_id, 0).is_err(), "conflicting termination reason failclosed"); assert_eq!(c.receipt_count(), 1); assert_eq!(c.terminations().len(), 1);
    // Operator can only disable/revoke; re-enable is policy precondition, still no active/revival without harness gesture and explicit synthetic ready.
    let _ = c.set_policy(true, 3).unwrap(); assert_eq!(c.status().projected, SyntheticConsentProjection::Ended(SyntheticTerminationReason::OperatorPolicyDisabled)); assert_no_permit(&mut c, r.session_id, 0); assert!(ready(&mut c, &r).is_err());
    // Synthetic receipt immutability: original snapshot and current history receipt are identical before/after termination and policy generation changes.
    let stored = c.receipt(r.session_id).unwrap().clone(); assert_eq!(&stored, &r); assert_eq!(stored.receipt_digest, r.receipt_digest);
}

#[test]
fn s03_s05_s06_s07_s08_no_ready_no_active_singleton_expiry_bindings_restart_no_revival() {
    // TTL bounds and stale-gesture/policy negative paths: no receipt/active/permit created by rejected synthetic grants.
    let mut c0 = boot(9, true, 1); assert_eq!(granted(&mut c0, 0).unwrap_err(), SyntheticDenyReason::InvalidTtl); assert_eq!(granted(&mut c0, MAX_SESSION_WALL_US + 1).unwrap_err(), SyntheticDenyReason::InvalidTtl); assert_eq!(c0.receipt_count(), 0); assert_eq!(c0.status().projected, SyntheticConsentProjection::NoConsent);
    let stale_policy = c0.policy_snapshot(); let _ = c0.set_policy(true, 2).unwrap(); let stale_gesture = new_gesture(&mut c0, 100); assert_eq!(c0.grant_synthetic(stale_gesture, stale_policy, route(), device(), sidecar(), SyntheticPurpose::LocalAsrVoiceQuery, SyntheticCaptureMode::PushToTalk, 100).unwrap_err(), SyntheticDenyReason::PolicyGenerationMismatch); assert_eq!(c0.receipt_count(), 0);
    let old_boot_gesture = new_gesture(&mut c0, 100); let _ = c0.restart_with_new_boot(SyntheticBootTag::harness(10)).unwrap(); let pol = c0.policy_snapshot(); assert_eq!(c0.grant_synthetic(old_boot_gesture, pol, route(), device(), sidecar(), SyntheticPurpose::LocalAsrVoiceQuery, SyntheticCaptureMode::PushToTalk, 100).unwrap_err(), SyntheticDenyReason::GestureBootMismatch); assert_eq!(c0.receipt_count(), 0);
    // PendingReady default deny + exact ready binding; wrong values rejected with zero active/permit; duplicate ready rejected after Active.
    let mut c = boot(10, true, 1); let r = granted(&mut c, 100).expect("grant"); assert_eq!(c.status().projected, SyntheticConsentProjection::GrantPendingReady); assert!(c.active_derived_synthetic_consent().is_none());
    assert_eq!(c.authorize_synthetic_work(r.session_id, 0).unwrap_err(), SyntheticDenyReason::ReadyRequired); assert!(c.active_derived_synthetic_consent().is_none());
    let mut wrong_digest = r.receipt_digest; wrong_digest.0[0] ^= 1;
    assert!(c.mark_synthetic_sidecar_ready(r.session_id, wrong_digest, r.boot_tag, r.session_epoch).is_err()); assert_eq!(c.status().projected, SyntheticConsentProjection::GrantPendingReady); assert!(c.active_derived_synthetic_consent().is_none());
    assert!(c.mark_synthetic_sidecar_ready(r.session_id, r.receipt_digest, r.boot_tag, r.session_epoch + 1).is_err()); assert!(c.mark_synthetic_sidecar_ready(r.session_id + 77, r.receipt_digest, r.boot_tag, r.session_epoch).is_err()); assert_eq!(c.status().projected, SyntheticConsentProjection::GrantPendingReady);
    ready(&mut c, &r).expect("exact ready"); assert_eq!(c.status().projected, SyntheticConsentProjection::Active); assert!(c.active_derived_synthetic_consent().is_some());
    let p = c.authorize_synthetic_work(r.session_id, r.issued_at_us).expect("active permit"); assert_eq!(p.session_id, r.session_id); assert_eq!(p.session_epoch, r.session_epoch); assert_eq!(p.receipt_digest, r.receipt_digest);
    assert_eq!(ready(&mut c, &r).unwrap_err(), SyntheticDenyReason::AlreadyReady);
    // S05 active second gesture rejected, no replacement/queue/auto renew; expiry boundary ends at now>=expires.
    let before_count = c.receipt_count(); let g2 = new_gesture(&mut c, 100); let pol = c.policy_snapshot(); assert_eq!(c.grant_synthetic(g2, pol, route(), device(), sidecar(), SyntheticPurpose::LocalAsrVoiceQuery, SyntheticCaptureMode::PushToTalk, 100).unwrap_err(), SyntheticDenyReason::SessionAlreadyActive); assert_eq!(c.receipt_count(), before_count); assert_eq!(c.status().projected, SyntheticConsentProjection::Active);
    assert!(c.advance_time(r.expires_at_us - 1).is_ok()); assert_eq!(c.status().projected, SyntheticConsentProjection::Active); assert!(c.authorize_synthetic_work(r.session_id, r.expires_at_us - 1).is_ok());
    let transition = c.advance_time(r.expires_at_us).unwrap(); assert!(matches!(transition, SyntheticTransition::Terminated { replayed: false, .. })); let s = c.status(); assert_eq!(s.projected, SyntheticConsentProjection::Ended(SyntheticTerminationReason::Expired)); assert_eq!(c.terminations().len(), 1); assert_eq!(c.terminations()[0].reason, SyntheticTerminationReason::Expired); assert!(s.current_session_id.is_none());
    assert!(c.authorize_synthetic_work(r.session_id, r.expires_at_us).is_err()); assert!(c.active_derived_synthetic_consent().is_none()); assert_eq!(c.receipt(r.session_id).unwrap(), &r, "old receipt immutable and not renewed");
    assert!(c.advance_time(r.expires_at_us + 5).is_ok()); assert_eq!(c.terminations().len(), 1, "expiry termination is emitted once, never auto-renewed"); assert!(c.advance_time(r.expires_at_us - 1).is_err(), "time cannot move backward");
    // New gesture after ended gets fresh session/epoch; old receipt never activates again.
    let r2 = granted(&mut c, 100).expect("new session after end"); assert!(r2.session_id > r.session_id && r2.session_epoch > r.session_epoch); ready(&mut c, &r2).unwrap(); assert_eq!(c.status().projected, SyntheticConsentProjection::Active); assert!(c.authorize_synthetic_work(r.session_id, c.now_us()).is_err()); assert_eq!(c.receipt(r.session_id).unwrap(), &r);

    // S06 policy disable/re-enable + policy generation change: Ended once, restore/re-enable never revives.
    let (mut c2, r) = active_core(20, 100); let old_term = c2.terminations().len(); assert_eq!(c2.set_policy(false, 2).unwrap(), SyntheticTransition::Terminated { termination_id: 1, replayed: false }); assert_eq!(c2.status().projected, SyntheticConsentProjection::Ended(SyntheticTerminationReason::OperatorPolicyDisabled)); assert_eq!(c2.terminations().len(), old_term + 1); assert_eq!(c2.terminations()[0].actor, SyntheticTerminationActor::SyntheticOperator); assert_no_permit(&mut c2, r.session_id, 0); assert!(ready(&mut c2, &r).is_err());
    let _ = c2.set_policy(true, 3).unwrap(); assert_eq!(c2.status().projected, SyntheticConsentProjection::Ended(SyntheticTerminationReason::OperatorPolicyDisabled)); assert_no_permit(&mut c2, r.session_id, 0); let r_new = granted(&mut c2, 100).unwrap(); assert!(r_new.session_id > r.session_id && r_new.session_epoch > r.session_epoch && r_new.policy_generation == 3); ready(&mut c2, &r_new).unwrap(); assert_eq!(c2.status().projected, SyntheticConsentProjection::Active);
    assert!(matches!(c2.synthetic_policy_changed(true, 4).unwrap(), SyntheticTransition::Terminated { .. })); assert_eq!(c2.status().projected, SyntheticConsentProjection::Ended(SyntheticTerminationReason::PolicyChanged)); assert_no_permit(&mut c2, r_new.session_id, 0); assert_eq!(c2.terminations().len(), 2);
    // Route/device/sidecar binding changes immediately terminate; restoring old value never revives.
    for which in [0u8, 1, 2] {
        let (mut cc, rr) = active_core(30 + which as u64, 100); let t = match which { 0 => cc.synthetic_route_changed(SyntheticOpaqueId::harness(0x999)).unwrap(), 1 => cc.synthetic_device_changed(SyntheticOpaqueId::harness(0x999)).unwrap(), _ => cc.synthetic_sidecar_changed(SyntheticOpaqueId::harness(0x999)).unwrap() };
        assert!(matches!(t, SyntheticTransition::Terminated { replayed: false, .. })); let reason = match which { 0 => SyntheticTerminationReason::RouteChanged, 1 => SyntheticTerminationReason::DeviceChanged, _ => SyntheticTerminationReason::SidecarChanged }; assert_eq!(cc.status().projected, SyntheticConsentProjection::Ended(reason)); assert_no_permit(&mut cc, rr.session_id, 0);
        // restore old harness values; old receipt remains Ended, must not revive.
        let _ = match which { 0 => cc.synthetic_route_changed(route()).unwrap(), 1 => cc.synthetic_device_changed(device()).unwrap(), _ => cc.synthetic_sidecar_changed(sidecar()).unwrap() }; assert_eq!(cc.status().projected, SyntheticConsentProjection::Ended(reason)); assert_no_permit(&mut cc, rr.session_id, 0); assert!(ready(&mut cc, &rr).is_err()); let r_new = granted(&mut cc, 100).unwrap(); assert!(r_new.session_id > rr.session_id && r_new.session_epoch > rr.session_epoch); assert_eq!(cc.receipt(rr.session_id).unwrap(), &rr);
    }
    // S07 restart new boot: live old session gets HostRestart history, projected state NoConsent, old receipts/ready cannot reactivate; policy may still be enabled.
    let (mut c3, r3) = active_core(40, 100); assert_eq!(c3.restart_with_new_boot(SyntheticBootTag::harness(40)).unwrap_err(), SyntheticDenyReason::BootMismatch);
    let trans = c3.restart_with_new_boot(SyntheticBootTag::harness(41)).unwrap(); assert!(matches!(trans, SyntheticTransition::Terminated { replayed: false, .. })); let s = c3.status(); assert_eq!(s.projected, SyntheticConsentProjection::NoConsent); assert_eq!(s.boot_tag, SyntheticBootTag::harness(41)); assert!(s.policy_enabled); assert_eq!(s.current_session_id, None); assert!(c3.active_derived_synthetic_consent().is_none()); assert!(c3.termination_for_session(r3.session_id).is_some()); assert_eq!(c3.termination_for_session(r3.session_id).unwrap().reason, SyntheticTerminationReason::HostRestart);
    assert_eq!(c3.authorize_synthetic_work(r3.session_id, 0).unwrap_err(), SyntheticDenyReason::BootMismatch); assert!(ready(&mut c3, &r3).is_err()); assert_eq!(c3.receipt(r3.session_id).unwrap(), &r3);
    let r4 = granted(&mut c3, 100).expect("new gesture on new boot permitted only by fresh synthetic gesture"); assert!(r4.session_id > r3.session_id && r4.session_epoch > r3.session_epoch && r4.boot_tag == SyntheticBootTag::harness(41)); assert_eq!(c3.status().projected, SyntheticConsentProjection::GrantPendingReady); assert_no_permit(&mut c3, r3.session_id, 0); assert_no_permit(&mut c3, r4.session_id, 0);

    // S08 repeated same termination idempotent same id; conflicting termination fails closed; receipt bytes/digest unchanged; append-only.
    let (mut c4, r4) = active_core(50, 100); let original = r4.clone(); let t1 = c4.synthetic_user_revoke(r4.session_id, 10).unwrap(); let id1 = match t1 { SyntheticTransition::Terminated { termination_id, replayed: false } => termination_id, other => panic!("unexpected {other:?}") };
    let t2 = c4.synthetic_user_revoke(r4.session_id, 10).unwrap(); assert_eq!(t2, SyntheticTransition::Terminated { termination_id: id1, replayed: true }); assert_eq!(c4.terminations().len(), 1); assert_eq!(c4.receipt(r4.session_id).unwrap(), &original);
    assert_eq!(c4.synthetic_operator_emergency_revoke(r4.session_id, 10).unwrap_err(), SyntheticDenyReason::TerminationConflict); assert_eq!(c4.terminations().len(), 1); assert_eq!(c4.receipt(r4.session_id).unwrap(), &original); assert_no_permit(&mut c4, r4.session_id, 10);
}

#[test]
fn s04_s08_s09_s10_s11_s12_s17_operator_authority_sidecar_events_n25_revoke_linearization_and_stop_bypass() {
    // S04 operator-sim emergency revoke ends live session, repeated same cause idempotent, cannot grant/renew/clear history.
    let (mut c, r) = active_core(60, 100); let p = c.authorize_synthetic_work(r.session_id, 0).expect("pre-revoke valid permit"); let before_receipts = c.receipt_count(); let t = c.synthetic_operator_emergency_revoke(r.session_id, 5).unwrap(); assert!(matches!(t, SyntheticTransition::Terminated { replayed: false, .. })); assert_eq!(c.status().projected, SyntheticConsentProjection::Ended(SyntheticTerminationReason::OperatorEmergencyRevoked)); assert_eq!(c.receipt_count(), before_receipts); assert_eq!(c.termination_for_session(r.session_id).unwrap().actor, SyntheticTerminationActor::SyntheticOperator);
    let t_again = c.synthetic_operator_emergency_revoke(r.session_id, 5).unwrap(); assert_eq!(t_again, SyntheticTransition::Terminated { termination_id: 1, replayed: true }); assert_eq!(c.terminations().len(), 1); assert_eq!(c.receipt(r.session_id).unwrap(), &r); assert!(c.synthetic_operator_disable(2).is_ok()); let _ = c.set_policy(true, 3).unwrap(); assert_eq!(c.status().projected, SyntheticConsentProjection::Ended(SyntheticTerminationReason::OperatorEmergencyRevoked)); assert!(p.session_id == r.session_id && c.authorize_synthetic_work(r.session_id, 5).is_err(), "old derived permit is inert after Ended; authorize rechecks core state"); assert!(c.synthetic_work_create(r.session_id, 5, SyntheticWorkState::Pending).is_err());
    // S09 synthetic sidecar not_ready / lost / protocol_error terminations, fixed reasons, zero permit.
    for (which, reason) in [(0u8, SyntheticTerminationReason::SidecarNotReady), (1, SyntheticTerminationReason::SidecarLost), (2, SyntheticTerminationReason::OtherSynthetic)] {
        let (mut cc, rr) = active_core(70 + which as u64, 100); let out = match which { 0 => cc.synthetic_sidecar_not_ready().unwrap(), 1 => cc.synthetic_sidecar_lost().unwrap(), _ => cc.synthetic_sidecar_protocol_error().unwrap() }; assert!(matches!(out, SyntheticTransition::Terminated { replayed: false, .. })); assert_eq!(cc.status().projected, SyntheticConsentProjection::Ended(reason)); assert_no_permit(&mut cc, rr.session_id, 0); assert_eq!(cc.receipt(rr.session_id).unwrap(), &rr);
    }
    // PendingReady sidecar lost ends without ever activating.
    let mut cp = boot(75, true, 1); let rp = granted(&mut cp, 100).unwrap(); cp.synthetic_sidecar_lost().unwrap(); assert_eq!(cp.status().projected, SyntheticConsentProjection::Ended(SyntheticTerminationReason::SidecarLost)); assert_no_permit(&mut cp, rp.session_id, 0);
    // S10/S11 N25 work ledger: Pending canceled, Started cancel-only not retracted, sealed/potential/committed/unknown retained; no new work after revoke; old permit inert.
    let (mut cw, rw) = active_core(80, 100); let w_pending = cw.synthetic_work_create(rw.session_id, 0, SyntheticWorkState::Pending).unwrap(); let w_started = cw.synthetic_work_create(rw.session_id, 0, SyntheticWorkState::StartedOrSent).unwrap(); let w_sealed = cw.synthetic_work_create(rw.session_id, 0, SyntheticWorkState::SealedManagementIntent).unwrap(); let w_potential = cw.synthetic_work_create(rw.session_id, 0, SyntheticWorkState::PotentiallyApplied).unwrap(); let w_committed = cw.synthetic_work_create(rw.session_id, 0, SyntheticWorkState::Committed).unwrap(); let w_unknown = cw.synthetic_work_create(rw.session_id, 0, SyntheticWorkState::Unknown).unwrap(); let old_permit = cw.authorize_synthetic_work(rw.session_id, 0).unwrap();
    let tr = cw.synthetic_user_revoke(rw.session_id, 10).unwrap(); assert!(matches!(tr, SyntheticTransition::Terminated { replayed: false, .. })); assert_eq!(cw.status().projected, SyntheticConsentProjection::Ended(SyntheticTerminationReason::SyntheticUserRevoked)); assert_eq!(cw.synthetic_work_record(w_pending).unwrap().state, SyntheticWorkState::Canceled); assert!(cw.synthetic_work_record(w_pending).unwrap().cancel_requested);
    assert_eq!(cw.synthetic_work_record(w_started).unwrap().state, SyntheticWorkState::StartedOrSent); assert!(cw.synthetic_work_record(w_started).unwrap().cancel_requested, "cancel may be requested for already-sent work, never claimed retracted"); for (id, state) in [(w_sealed, SyntheticWorkState::SealedManagementIntent), (w_potential, SyntheticWorkState::PotentiallyApplied), (w_committed, SyntheticWorkState::Committed), (w_unknown, SyntheticWorkState::Unknown)] { let w = cw.synthetic_work_record(id).unwrap(); assert_eq!(w.state, state); assert!(!w.cancel_requested); }
    let wc = cw.status().work_counts; assert_eq!((wc.pending, wc.canceled, wc.started_or_sent, wc.sealed_management_intent, wc.potentially_applied, wc.committed, wc.unknown), (0, 1, 1, 1, 1, 1, 1));
    assert_no_permit(&mut cw, rw.session_id, 10); assert!(cw.synthetic_work_create(rw.session_id, 10, SyntheticWorkState::Pending).is_err(), "no new synthetic work after revoke"); assert_eq!(old_permit.session_epoch, rw.session_epoch); assert!(cw.synthetic_work_record(w_sealed).is_some() && cw.synthetic_work_record(w_committed).is_some() && cw.synthetic_work_record(w_unknown).is_some(), "sealed/applied/committed/unknown truth retained, not rolled back/replayed");
    let _ = cw.advance_time(99).unwrap(); assert_eq!(cw.synthetic_work_record(w_pending).unwrap().state, SyntheticWorkState::Canceled); assert_eq!(cw.terminations().len(), 1);
    // S17 linearization: revoke vs expiry is one serial event order; no dual termination, no revival; repeated same termination idempotent.
    let (mut ce, re) = active_core(90, 100); let exp = ce.advance_time(re.expires_at_us).unwrap(); assert!(matches!(exp, SyntheticTransition::Terminated { replayed: false, .. })); assert_eq!(ce.status().projected, SyntheticConsentProjection::Ended(SyntheticTerminationReason::Expired)); assert_eq!(ce.synthetic_user_revoke(re.session_id, re.expires_at_us).unwrap_err(), SyntheticDenyReason::TerminationConflict); assert_eq!(ce.terminations().len(), 1); assert_eq!(ce.terminations()[0].reason, SyntheticTerminationReason::Expired); assert_no_permit(&mut ce, re.session_id, re.expires_at_us);
    let (mut cr, rr) = active_core(91, 100); let rev = cr.synthetic_user_revoke(rr.session_id, 50).unwrap(); assert!(matches!(rev, SyntheticTransition::Terminated { replayed: false, .. })); assert_eq!(cr.advance_time(rr.expires_at_us).unwrap(), SyntheticTransition::Unchanged); assert_eq!(cr.terminations().len(), 1); assert_eq!(cr.terminations()[0].reason, SyntheticTerminationReason::SyntheticUserRevoked); assert_eq!(cr.synthetic_user_revoke(rr.session_id, rr.expires_at_us).unwrap(), SyntheticTransition::Terminated { termination_id: 1, replayed: true }); assert_eq!(cr.terminations().len(), 1); assert_eq!(cr.receipt(rr.session_id).unwrap(), &rr); assert_no_permit(&mut cr, rr.session_id, rr.expires_at_us);
    // S12 Stop bypasses consent in every state including missing sidecar; no ack/ready required; pending canceled but sealed/committed retained; Stop is not blocked by revocation/expiry.
    let mut cs = SyntheticConsentCore::new_boot(SyntheticBootTag::harness(100)); let s_no = cs.synthetic_stop_event(); assert!(s_no.bypassed_consent && s_no.termination_id.is_none()); assert!(cs.status().synthetic_only);
    let mut cp = boot(101, true, 1);
    let _rp = granted(&mut cp, 100).unwrap();
    let s_pending = cp.synthetic_stop_event();
    assert!(s_pending.bypassed_consent && s_pending.termination_id.is_some());
    assert_eq!(
        cp.status().projected,
        SyntheticConsentProjection::Ended(SyntheticTerminationReason::Stop)
    );
    let (mut ca, ra) = active_core(102, 100); let wp = ca.synthetic_work_create(ra.session_id, 0, SyntheticWorkState::Pending).unwrap(); let wsealed = ca.synthetic_work_create(ra.session_id, 0, SyntheticWorkState::SealedManagementIntent).unwrap(); let s_active = ca.synthetic_stop_event(); assert!(s_active.bypassed_consent && s_active.termination_id.is_some()); assert_eq!(ca.synthetic_work_record(wp).unwrap().state, SyntheticWorkState::Canceled); assert_eq!(ca.synthetic_work_record(wsealed).unwrap().state, SyntheticWorkState::SealedManagementIntent); assert_eq!(ca.status().projected, SyntheticConsentProjection::Ended(SyntheticTerminationReason::Stop)); assert_no_permit(&mut ca, ra.session_id, 0);
    let (mut ce2, re2) = active_core(103, 100); let _ = ce2.advance_time(re2.expires_at_us).unwrap(); let s_ended = ce2.synthetic_stop_event(); assert!(s_ended.bypassed_consent && s_ended.termination_id.is_none()); assert_eq!(ce2.status().stop_count, 1);
    let mut cl = boot(104, true, 1); let rl = granted(&mut cl, 100).unwrap(); let _ = rl; cl.synthetic_sidecar_lost().unwrap(); let s_lost = cl.synthetic_stop_event(); assert!(s_lost.bypassed_consent); assert_eq!(cl.status().stop_count, 1); assert_eq!(s_lost.at_us, cl.now_us());
    // S13/S14 status/audit privacy & pure memory: only synthetic metadata; canaries never enter (no text/audio/path fields exist), no tenant secrets/external files.
    let canary = "PHASE128-CANARY-RAW-TRANSCRIPT-MUST-NEVER-LEAK";
    let status_dbg = format!("{:?}", cw.status()); let audit_dbg = format!("{:?}", cw.synthetic_audit_log()); let receipt_dbg = format!("{:?}", cw.receipt(rw.session_id).unwrap());
    for text in [&status_dbg, &audit_dbg, &receipt_dbg] { assert!(!text.contains(canary) && !text.contains("transcript") && !text.contains("raw_audio") && !text.contains("pcm") && !text.contains("path")); }
    assert!(cw.synthetic_audit_log().iter().all(|e| e.work_id.is_none() || e.work_id.unwrap() <= 6)); assert!(cw.status().synthetic_only && !cw.status().real_user_consent); assert_eq!(cw.status().receipt_count, 1); assert!(cw.status().deny_count > 0 && cw.status().permit_count > 0);
}
