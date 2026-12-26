#![cfg(feature = "sqlite")]
//! P08 r8: P05 clearance/content classes survive checkpoint restore on both
//! Harness and ArchiveHost; lowering/removing grants never resurrects access.
use hyperreactor_kernel::{
    Ring,
    archive_host::RoundRef,
    field_acl::FieldAccess,
    history::{ContentClass, Verb},
    host::{Host, HostDeps, ManualClock, config::HostConfig, testing::{RecordingDevice, RecordingOutput, scene}},
    security::{Mode, Policy, Rule},
    sql_source::SqlText,
    transport::{TransportEvent, testing::{ScriptedTransport, Step}},
    triggers::Event,
};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
const NOW:u64=1_000_000; const LATE:u64=99_000_000_000_000;
const MASK:ContentClass=ContentClass(3);
fn open_policy()->Policy{let mut p=Policy::default();for r in [Rule::TargetIdentity,Rule::HitTestMissing,Rule::HitTestFailed,Rule::UnidentifiedTarget]{p.set(r,Mode::Off);}p}
fn config_text(dir:&Path)->String{
    let model=dir.join("model.json"); std::fs::write(&model,r#"{"scripts":[[{"type":"completed"}]]}"#).unwrap();
    let arch=dir.join("archive.sqlite").to_string_lossy().replace('\\', "/"); let cp=dir.join("state.json").to_string_lossy().replace('\\', "/"); let model=model.to_string_lossy().replace('\\', "/");
    json!({"device":{"url":"page.html"},"kernel":{"slots":8},"tools":{"enabled":false},"panel":{"port":0},"model":{"kind":"script","path":model},
      "archive":{"mode":"durable","path":arch},"checkpoint":{"mode":"durable","path":cp,"fsync":"FULL"},"recovery":{"on_restart":"pause"},
      "triggers":[{"slot":0,"ring":"system","owner":"host","clearance":2,"content_classes":["security","privacy"],"rights":["fire","renew","commit","inference","view","signal"],
        "source":{"kind":"external","external":{"channel":"op"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},
        "input":{"blocks":[{"kind":"text","text":"p05 recovery regression"}]},"lifecycle":{"renew_mode":"auto"}}]}).to_string()
}
fn deps()->HostDeps{let mut d=HostDeps::new(Arc::new(RecordingDevice::new(scene("https://example.com/p05-r8",1,1))));d.output=Arc::new(RecordingOutput::new());d.model=Some(Arc::new(ScriptedTransport::new(vec![vec![Step::Event(TransportEvent::TextDelta("CANARY-P05-R8-CREDENTIAL".into())),Step::Event(TransportEvent::Completed{usage:None})]])));d.clock=Arc::new(ManualClock::new(NOW));d}
struct StaticWorld{dir:std::path::PathBuf,host:Host,t1:hyperreactor_kernel::Handle,node:i64,canary:String}
fn boot_static(tag:&str)->StaticWorld{
    let dir=std::env::temp_dir().join(format!("hr-r8-p05-{tag}-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let text=config_text(&dir); let (mut config,resolved)=HostConfig::check(&text,NOW).expect("formal host config"); config.security.policy=open_policy();
    let mut host=Host::try_new(config,deps()).expect("Host1"); let t1=host.register_planned(&resolved.triggers[0],NOW).expect("register planned");
    assert_eq!(host.deliver(Event::ExternalChannel{channel:"op".into()},NOW+1_000),1,"static configured model round starts");
    let mut now=NOW+2_000; for _ in 0..1_000 { host.step(now); now+=1_000; if host.rounds().is_empty()&&host.llm_rounds().is_empty(){break;} std::thread::sleep(std::time::Duration::from_millis(1)); }
    assert!(host.rounds().is_empty()&&host.llm_rounds().is_empty(),"static model round settled");
    host.archive_mut().await_writes(std::time::Duration::from_secs(2));
    let node=host.archive().head(Some(t1)).expect("committed branch node archived"); host.archive_mut().label(node,Some("T1"),Some(2)).unwrap(); host.label_content(node,MASK,ContentClass::NONE).unwrap();
    let canary="CANARY-P05-R8-CREDENTIAL";
    StaticWorld{dir,host,t1,node,canary:canary.to_owned()}
}
fn reopen_text(dir:&Path)->Host{let text=config_text(dir);let (mut config,_)=HostConfig::check(&text,NOW).unwrap();config.security.policy=open_policy();Host::try_new(config,deps()).expect("recovered Host")}
fn full_read(host:&Host,h:hyperreactor_kernel::Handle,ring:Ring,node:i64)->bool{let Some(p)=host.archive().principal_for(h,ring) else{return false;};let Ok(conn)=host.archive().open_connection() else{return false;};conn.may_read(&p,node).unwrap_or(false)}
fn sql_has_canary(host:&Host,h:hyperreactor_kernel::Handle,ring:Ring,node:i64,canary:&str)->bool{
    let q=format!("SELECT body FROM items WHERE cp = {node}");
    match host.archive().sql_query(&RoundRef::trigger(h,ring,0),&q,&[]){Ok(SqlText::Rows{text,..})=>text.contains(canary),Ok(_)|Err(_)=>false}
}
fn archive_snapshot(host:&Host,h:hyperreactor_kernel::Handle,node:i64)->bool{
    let Some(p)=host.archive().principal_for(h,Ring::System) else{return false;}; let Ok(conn)=host.archive().open_connection() else{return false;};
    let cp=node.to_string(); let rows=conn.select_as(&p,"SELECT json_extract(body,'$.content') AS content FROM items WHERE cp = ?1",&[cp.as_str()]).unwrap_or_default();
    !rows.is_empty() && rows.iter().any(|r|r.iter().any(|v|v.as_str().map_or(false,|s|s.contains("CANARY-P05-R8"))))
}
fn harness_maps(host:&Host)->(u8,ContentClass){let cp=host.harness().checkpoint_export().unwrap();(cp.clearance.get("T1").copied().unwrap_or(0),cp.classes.unwrap_or_default().get("T1").copied().unwrap_or_default())}

#[test]
fn static_p05_clearance_and_multiple_classes_survive_checkpoint_on_both_sides(){
    let mut w=boot_static("static"); let t1=w.t1; let node=w.node; let ring=Ring::System;
    assert!(w.host.archive().reaches(t1,ring,node,Verb::Read).unwrap() && w.host.archive().reaches(t1,ring,node,Verb::Edit).unwrap());
    assert!(full_read(&w.host,t1,ring,node) && archive_snapshot(&w.host,t1,node) && sql_has_canary(&w.host,t1,ring,node,&w.canary));
    let before=w.host.archive().principal_for(t1,ring).unwrap(); assert_eq!((before.clearance(),before.allowed_classes()),(2,MASK)); assert_eq!(harness_maps(&w.host),(2,MASK));
    let rev=w.host.checkpoint_now().unwrap(); let dir=w.dir.clone(); drop(w);
    let host=reopen_text(&dir); assert_eq!(host.recovery_report().unwrap().revision,rev);
    let t1r=host.harness().resolve("T1").unwrap(); assert_eq!(host.kernel().state(t1r).unwrap().status(),hyperreactor_kernel::contract::Status::Paused);
    let p=host.archive().principal_for(t1r,ring).unwrap(); assert_eq!((p.clearance(),p.allowed_classes()),(2,MASK),"restored ArchiveHost principal");
    assert_eq!(harness_maps(&host),(2,MASK),"restored Harness clearance/classes");
    assert!(host.archive().reaches(t1r,ring,node,Verb::Read).unwrap() && host.archive().reaches(t1r,ring,node,Verb::Edit).unwrap(),"both archive reaches restored without manual setters");
    assert!(full_read(&host,t1r,ring,node) && archive_snapshot(&host,t1r,node) && sql_has_canary(&host,t1r,ring,node,"CANARY-P05-R8"),"may_read/select/SQL under restored principal");
    assert!(host.archive().prefix_for(&p,node).is_ok(),"reader prefix reconstruction allowed");
    let conn=host.archive().open_connection().unwrap(); let ni=conn.node(node).unwrap().unwrap(); assert_eq!((ni.clearance,ni.content_classes),(2,MASK),"node labels retained independent of credentials");
    drop(host); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn legacy_snapshot_without_p05_credential_fields_fails_closed_on_both_sides(){
    let mut w=boot_static("legacy"); let t1=w.t1; let node=w.node; let ring=Ring::System;
    assert!(full_read(&w.host,t1,ring,node)); assert!(w.host.checkpoint_now().is_ok()); let dir=w.dir.clone(); drop(w);
    let path=dir.join("state.json"); let raw=std::fs::read_to_string(&path).unwrap();
    let mut value:serde_json::Value=serde_json::from_str(&raw).unwrap(); value["payload"]["harness"].as_object_mut().unwrap().remove("classes"); value["payload"]["host"].as_object_mut().unwrap().remove("archive_identities");
    let mut envelope:hyperreactor_kernel::checkpoint::CheckpointEnvelope=serde_json::from_value(value).unwrap(); assert!(envelope.payload.harness.classes.is_none() && envelope.payload.host.archive_identities.is_none());
    envelope.checksum=hyperreactor_kernel::checkpoint::payload_checksum(&envelope.payload).unwrap(); std::fs::write(&path,serde_json::to_string(&envelope).unwrap()).unwrap();
    let host=reopen_text(&dir); let t1r=host.harness().resolve("T1").unwrap(); let p=host.archive().principal_for(t1r,ring).unwrap(); assert_eq!((p.clearance(),p.allowed_classes()),(0,ContentClass::NONE),"legacy snapshot must not silently promote old clearance/config");
    assert_eq!(harness_maps(&host),(0,ContentClass::NONE),"Harness legacy credentials cleared fail-closed");
    assert!(!full_read(&host,t1r,ring,node)); assert!(!host.archive().reaches(t1r,ring,node,Verb::Read).unwrap()); assert!(!sql_has_canary(&host,t1r,ring,node,"CANARY-P05-R8"));
    let cp=host.harness().checkpoint_export().unwrap(); assert!(cp.clearance.is_empty() && cp.classes.unwrap_or_default().is_empty());
    drop(host); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn lowered_clearance_and_removed_content_classes_persist_and_do_not_revive(){
    let mut w=boot_static("lower"); let node=w.node; let ring=Ring::System;
    assert!(w.host.checkpoint_now().is_ok()); let dir=w.dir.clone(); drop(w);
    let mut host=reopen_text(&dir); let t1a=host.harness().resolve("T1").unwrap(); assert!(full_read(&host,t1a,ring,node),"restored high credential initially reads");
    host.set_clearance(t1a,1); host.set_content_classes(t1a,ContentClass::PRIVACY);
    let pa=host.archive().principal_for(t1a,ring).unwrap(); assert_eq!((pa.clearance(),pa.allowed_classes()),(1,ContentClass::PRIVACY)); assert_eq!(harness_maps(&host),(1,ContentClass::PRIVACY));
    assert!(!full_read(&host,t1a,ring,node),"lowered clearance + removed security class deny mixed-class high node");
    assert!(!host.archive().reaches(t1a,ring,node,Verb::Read).unwrap()); assert!(!sql_has_canary(&host,t1a,ring,node,"CANARY-P05-R8")); assert!(host.archive().prefix_for(&pa,node).is_err());
    assert!(host.checkpoint_now().is_ok()); drop(host);
    let mut host2=reopen_text(&dir); let t1b=host2.harness().resolve("T1").unwrap(); let pb=host2.archive().principal_for(t1b,ring).unwrap(); assert_eq!((pb.clearance(),pb.allowed_classes()),(1,ContentClass::PRIVACY),"downgraded credentials persisted, not revived from original config");
    assert_eq!(harness_maps(&host2),(1,ContentClass::PRIVACY)); assert!(!full_read(&host2,t1b,ring,node)); assert!(!host2.archive().reaches(t1b,ring,node,Verb::Read).unwrap()); assert!(!sql_has_canary(&host2,t1b,ring,node,"CANARY-P05-R8"));
    host2.set_clearance(t1b,0); host2.set_content_classes(t1b,ContentClass::NONE); assert!(host2.checkpoint_now().is_ok()); drop(host2);
    let host3=reopen_text(&dir); let t1c=host3.harness().resolve("T1").unwrap(); let pc=host3.archive().principal_for(t1c,ring).unwrap(); assert_eq!((pc.clearance(),pc.allowed_classes()),(0,ContentClass::NONE)); assert_eq!(harness_maps(&host3),(0,ContentClass::NONE)); assert!(!full_read(&host3,t1c,ring,node));
    drop(host3); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn own_branch_revoked_row_reused_by_field_restricted_successor_is_not_carried_or_revived(){
    use hyperreactor_kernel::history::{Principal as HP, Scope as HS};
    let mut w=boot_static("ownreuse"); let node=w.node; let ring=Ring::System; assert!(full_read(&w.host,w.t1,ring,node));
    assert!(w.host.checkpoint_now().is_ok()); let dir=w.dir.clone(); let old_state=std::fs::read(dir.join("state.json")).unwrap();
    let conn=w.host.archive().open_connection().unwrap(); let old:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T1"&&g.scope==HS::Branch&&g.fields.is_none()).map(|g|(g.id,g.verb,g.node)).collect(); drop(conn);
    assert!(old.len()>=2,"own branch Read/Edit rows before snapshot: {old:?}"); let ids:Vec<i64>=old.iter().map(|(id,_,_)|*id).collect(); let read_ids:Vec<i64>=old.iter().filter(|(_,v,_)|*v==Verb::Read).map(|(id,_,_)|*id).collect();
    assert_eq!(w.host.archive_mut().revoke_grant_ids(&ids),ids.len(),"all own branch rows revoked for reuse attack");
    let new_id=w.host.archive_mut().grant(&HP::host(),"T1",Verb::Read,HS::Branch,node,Some(&["role"])).unwrap();
    assert!(read_ids.contains(&new_id),"field-restricted successor reused an old own Read id: old={old:?} new={new_id}");
    drop(w); std::fs::write(dir.join("state.json"),&old_state).unwrap();
    let mut host=reopen_text(&dir); let t1r=host.harness().resolve("T1").unwrap(); let p=host.archive().principal_for(t1r,ring).unwrap(); assert_eq!((p.clearance(),p.allowed_classes()),(2,MASK));
    assert!(!full_read(&host,t1r,ring,node),"old own-branch full Read is not revived from reused id successor");
    let conn=host.archive().open_connection().unwrap(); let rows:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T1"&&g.scope==HS::Branch).map(|g|(g.id,g.verb,g.node,g.fields)).collect(); drop(conn);
    assert_eq!(rows.len(),1,"no whole own-branch Read/Edit row resurrected or newly issued: {rows:?}"); assert_eq!(rows[0].0,new_id); assert_eq!(rows[0].1,Verb::Read); assert_eq!(rows[0].3,Some(FieldAccess::from_legacy(vec!["role".to_string()])));
    {let conn=host.archive().open_connection().unwrap(); assert!(!conn.may_read(&p,node).unwrap(),"projection-only successor is not full may_read");} assert!(host.archive().reaches(t1r,ring,node,Verb::Read).unwrap(),"restricted row still reaches its allowed fields"); assert!(!host.archive().reaches(t1r,ring,node,Verb::Edit).unwrap(),"own Edit row was revoked and not revived");
    assert!(host.archive().prefix_for(&p,node).is_err(),"field-restricted reader may not reconstruct full prefix");
    assert!(host.checkpoint_now().is_ok()); drop(host);
    let again=reopen_text(&dir); let t1s=again.harness().resolve("T1").unwrap(); assert!(!full_read(&again,t1s,ring,node),"own-branch restriction remains after another restart");
    drop(again); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn archive_principal_override_is_persisted_in_archive_identities(){
    use hyperreactor_kernel::history::Principal;
    let mut w=boot_static("override"); let t1=w.t1; let ring=Ring::System; assert!(full_read(&w.host,t1,ring,w.node));
    let overridden=Principal::new("T1",Ring::Supervisor,1).unwrap().with_allowed_classes(ContentClass::PRIVACY);
    w.host.archive_mut().set_principal(t1,overridden.clone()); assert_eq!(w.host.archive().principal_for(t1,ring),Some(overridden.clone()));
    assert!(w.host.checkpoint_now().is_ok()); let dir=w.dir.clone(); drop(w);
    let host=reopen_text(&dir); let t1r=host.harness().resolve("T1").unwrap(); assert_eq!(host.archive().principal_for(t1r,ring),Some(overridden),"ArchiveHost principal override restored exactly");
    let maps=harness_maps(&host); assert_eq!(maps,(2,MASK),"Harness own credential maps remain the dual-setter snapshot while Archive override is separate state");
    drop(host); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn branchless_pre_r7_legacy_acl_is_refused_fail_closed_before_mutation(){
    let mut w=boot_static("legacyrefuse"); assert!(w.host.checkpoint_now().is_ok()); let dir=w.dir.clone(); drop(w);
    let path=dir.join("state.json"); let raw=std::fs::read_to_string(&path).unwrap(); let mut value:serde_json::Value=serde_json::from_str(&raw).unwrap();
    value["payload"]["harness"].as_object_mut().unwrap().remove("classes"); value["payload"]["host"].as_object_mut().unwrap().remove("archive_identities");
    let acl=value["payload"]["host"]["archive_acl"].as_array_mut().unwrap(); assert!(!acl.is_empty()); for entry in acl { let obj=entry.as_object_mut().unwrap(); obj.remove("fingerprint"); obj.remove("branch"); }
    let mut env:hyperreactor_kernel::checkpoint::CheckpointEnvelope=serde_json::from_value(value).unwrap(); assert!(env.payload.host.archive_acl.iter().all(|a|a.fingerprint.is_none()&&a.branch.is_none()));
    env.checksum=hyperreactor_kernel::checkpoint::payload_checksum(&env.payload).unwrap(); std::fs::write(&path,serde_json::to_string(&env).unwrap()).unwrap();
    let text=config_text(&dir); let (mut config,_)=HostConfig::check(&text,NOW).unwrap(); config.security.policy=open_policy();
    let err=match Host::try_new(config,deps()){Ok(_)=>panic!("branchless legacy ACL snapshot must be rejected"),Err(error)=>error};
    assert!(err.contains("legacy pre-r8 archive ACL entry")&&err.contains("refusing unsafe migration"),"clear fail-closed migration error: {err}");
    let _=std::fs::remove_dir_all(&dir);
}
