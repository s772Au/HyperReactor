#![cfg(feature = "sqlite")]
//! PHASE50: pinned PreparedImage keyframes persist through formal Host commit,
//! archive reload, restart, rewind and budget compaction. The pinned marker is
//! archive/history metadata only; provider input stays on the old image schema.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    budget::{ModelLimits, Op as BudgetOp, StepKind},
    contract::{TriggerConfig, config::{BlockKind, BlockSpec, ExternalSpec, FeedSpec, FeedWindow, LatestWindow, Protocol, RenewMode, SourceKind, TargetKind}},
    host::{Host, HostDeps, ManualClock, assembly::{PreparedBlock, PreparedImage, PreparedSample, capture_feed_key}, config::{ArchiveMode, CheckpointMode, HostConfig}, testing::{RecordingDevice, RecordingOutput, scene}},
    media::frame::Annotation,
    security::{Mode, Policy, Rule},
    transport::{TransportEvent, testing::{ScriptedTransport, Step}},
    triggers::Event,
};
use serde_json::{Value, json};
use std::{path::{Path, PathBuf}, sync::atomic::{AtomicU64, Ordering}, time::Duration};
const NOW: u64 = 1_000_000;
static NEXT: AtomicU64 = AtomicU64::new(1);
fn dir(tag:&str)->PathBuf { let d=std::env::temp_dir().join(format!("hr-phase50-{tag}-{}-{}",std::process::id(),NEXT.fetch_add(1,Ordering::SeqCst))); let _=std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap(); d }
fn open_policy()->Policy { let mut p=Policy::default(); for r in [Rule::TargetIdentity,Rule::HitTestMissing,Rule::HitTestFailed,Rule::UnidentifiedTarget] { p.set(r,Mode::Off); } p }
fn feed()->FeedSpec { FeedSpec{id:0,window:FeedWindow{latest:Some(LatestWindow::default()),..Default::default()},..Default::default()} }
fn trigger(channel:&str, rewind:Option<u64>)->TriggerConfig {
    let mut c=TriggerConfig::default(); c.source.kind=SourceKind::External; c.source.external=Some(ExternalSpec{channel:channel.to_owned()}); c.target.kind=TargetKind::Llm; c.inference.protocol=Protocol::Functions;
    c.input.blocks=vec![BlockSpec{kind:BlockKind::Text,text:"watch the keyframe".to_owned(),..Default::default()}]; c.input.tools.core=false; c.input.tools.tail=Vec::new();
    c.capture.feeds=vec![feed()]; c.limits.max_fires=Some(100); c.limits.expires_at_us=Some(1_000_000_000_000); c.lifecycle.renew_mode=RenewMode::Auto; c.context.rewind_after=rewind; c
}
fn config(path:Option<&Path>, context:u64)->HostConfig {
    let mut c=HostConfig::default(); c.tools.enabled=false; c.security.policy=open_policy(); c.concurrency.slots=8;
    c.budget.model=Some(ModelLimits{name:"phase50-pinned".to_owned(),context,max_output:24,default_output:24,..Default::default()});
    if let Some(d)=path { c.archive.path=Some(d.join("archive.sqlite").to_string_lossy().into_owned()); c.archive.mode=Some(ArchiveMode::Durable); c.checkpoint.mode=CheckpointMode::Durable; c.checkpoint.path=Some(d.join("state.json").to_string_lossy().into_owned()); }
    c
}
fn deps(model:ScriptedTransport)->HostDeps { let mut d=HostDeps::new(std::sync::Arc::new(RecordingDevice::new(scene("https://example.com/phase50",1,1)))); d.output=std::sync::Arc::new(RecordingOutput::new()); d.model=Some(std::sync::Arc::new(model)); d.clock=std::sync::Arc::new(ManualClock::new(NOW)); d }
fn done(text:&str)->Vec<Step> { vec![Step::Event(TransportEvent::TextDelta(text.to_owned())),Step::Event(TransportEvent::Completed{usage:None})] }
fn image(url:&str,pinned:bool,now:u64,note:Option<&str>)->PreparedImage { PreparedImage{url:url.to_owned(),width:64,height:48,pinned,captured_us:now,annotations:note.map(|label|vec![Annotation{kind:"overlay".to_owned(),bbox:None,label:label.to_owned(),clickable:false}]).unwrap_or_default()} }
fn stage(host:&mut Host,h:Handle,images:Vec<PreparedImage>,now:u64) { let generation=host.scene().generation; host.staged_for_mut(h).expect("live staging scope").install(PreparedBlock{feed:capture_feed_key(0),sample:PreparedSample::Images(images),prepared_us:now,generation}); }
fn observe(host:&mut Host,now:&mut u64) { for _ in 0..5000 { *now+=1_000; host.step(*now); if host.scene().observed { return; } std::thread::sleep(Duration::from_micros(100)); } panic!("scene was not observed"); }
fn pump(host:&mut Host,transport:&ScriptedTransport,now:&mut u64,channel:&str,expect_delta:usize) {
    let before=transport.requests().len();
    host.deliver(Event::ExternalChannel{channel:channel.to_owned()},*now);
    let mut idle=0;
    for _ in 0..20_000 {
        *now+=1_000; host.step(*now);
        if host.rounds().is_empty()&&host.llm_rounds().is_empty() {
            if transport.requests().len()>=before+expect_delta {
                host.archive_mut().await_writes(Duration::from_secs(2));
                idle+=1; if idle>=2 { break; }
            } else { idle+=1; if idle>=8 { break; } }
        } else { idle=0; }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert_eq!(transport.requests().len(),before+expect_delta,"expected request delta for {channel}; aborts={:?}",host.bus().snapshot(0).into_iter().filter(|e|e.kind==hyperreactor_kernel::obs::EventKind::RoundAborted).map(|e|e.data).collect::<Vec<_>>());
}
fn head(host:&Host,h:Handle)->i64 { host.archive().head(Some(h)).expect("visible head") }
fn history(host:&Host,node:i64)->Vec<Value> { host.harness().archive().expect("archive").load(node).expect("load").items().cloned().collect() }
fn image_parts(items:&[Value])->Vec<Value> { items.iter().flat_map(|i|i["content"].as_array().into_iter().flatten().filter(|p|p["type"]=="input_image").cloned()).collect() }
fn assert_wire_has_no_internal_pin(request:&hyperreactor_kernel::transport::ModelRequest) {
    let s=serde_json::to_string(&request.input).unwrap(); assert!(!s.contains("\"pinned\""),"provider request input must not carry host-only pinned metadata: {s}");
    for item in &request.input { if let Some(parts)=item["content"].as_array() { for p in parts { if p["type"]=="input_image" { assert!(p.get("pinned").is_none(),"image part provider wire must be clean: {p}"); } } } }
}

#[test]
fn pinned_keyframe_commit_reload_restart_and_rewind_keep_archive_identity_and_clean_wire() {
    let d=dir("durable"); let mut now=NOW+10_000;
    let t1=ScriptedTransport::new(vec![done("first")]); let mut h1=Host::try_new(config(Some(&d),8_000),deps(t1.clone())).expect("durable host1"); observe(&mut h1,&mut now);
    let a=h1.register(0,Ring::Reactor,Rights::ALL,std::sync::Arc::new(trigger("go",None)),NOW).expect("trigger A");
    let urls=("data:image/png;base64,PHASE50-PINNED-KEYFRAME","data:image/png;base64,PHASE50-UNPINNED-FRAME");
    stage(&mut h1,a,vec![image(urls.0,true,now,Some("pinned-keyframe-note")),image(urls.1,false,now,Some("unpinned-note"))],now);
    pump(&mut h1,&t1,&mut now,"go",1);
    let reqs=t1.requests(); assert_eq!(reqs.len(),1); assert_wire_has_no_internal_pin(&reqs[0]);
    let first=head(&h1,a); let items=history(&h1,first); let parts=image_parts(&items);
    let pa=parts.iter().find(|p|p["image_url"]==json!(urls.0)).expect("pinned history image");
    let pb=parts.iter().find(|p|p["image_url"]==json!(urls.1)).expect("unpinned history image");
    assert_eq!(pa["pinned"],json!(true),"PreparedImage.pinned=true committed as explicit history metadata");
    assert!(pb.get("pinned").is_none(),"unpinned image stays old shape (no fake pin): {pb}");
    assert_eq!(pa["detail"],json!("high"));
    let ka:std::collections::BTreeSet<&str>=pa.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(ka.into_iter().collect::<std::collections::BTreeSet<_>>(),["detail","image_url","pinned","type"].into_iter().collect(),"only type/image_url/detail/pinned on pinned image; no extra raw bytes or duplicate payload: {pa}");
    let kb:std::collections::BTreeSet<&str>=pb.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(kb,["detail","image_url","type"].into_iter().collect(),"unpinned part stays exactly type/image_url/detail");
    let old_json=serde_json::to_string(&items).unwrap(); assert_eq!(old_json.matches(urls.0).count(),1,"image URL stored once, no raw duplicate");
    // Rewind trigger anchored on the pinned node: after one commit it returns to this exact prefix.
    let b=h1.register(1,Ring::Reactor,Rights::ALL,std::sync::Arc::new(trigger("rew",Some(1))),now).expect("trigger B");
    let anchor_prefix=h1.archive().prefix(first).unwrap(); assert!(h1.kernel_mut().retarget_prompt_from(b,anchor_prefix,Some(first)));
    stage(&mut h1,b,vec![image("data:image/png;base64,PHASE50-REWIND-EXTRA",false,now,None)],now);
    pump(&mut h1,&t1,&mut now,"rew",1);
    let rew_req=t1.requests(); assert_eq!(rew_req.len(),2); assert_wire_has_no_internal_pin(&rew_req[1]);
    let rew_json=serde_json::to_string(&rew_req[1].input).unwrap(); assert!(rew_json.contains("PHASE50-PINNED-KEYFRAME"),"rewind child read pinned anchor history: {rew_json}");
    // Second round after rewind_after=1 must run from the same pinned anchor again, not the committed child.
    stage(&mut h1,b,vec![image("data:image/png;base64,PHASE50-REWIND-AFTER",false,now,None)],now);
    pump(&mut h1,&t1,&mut now,"rew",1);
    let reqs2=t1.requests(); assert_eq!(reqs2.len(),3); assert_wire_has_no_internal_pin(&reqs2[2]);
    let after_json=serde_json::to_string(&reqs2[2].input).unwrap(); assert!(after_json.contains("PHASE50-PINNED-KEYFRAME"),"post-rewind request still reads pinned anchor image");
    assert!(!after_json.contains("PHASE50-REWIND-EXTRA"),"post-rewind request restarted from the anchor, not the abandoned child");
    let anchor_again=image_parts(&history(&h1,first)); assert!(anchor_again.iter().any(|p|p["image_url"]==json!(urls.0) && p["pinned"]==json!(true)),"anchor stays immutable and pinned after rewind");
    assert_eq!(serde_json::to_string(&history(&h1,first)).unwrap(),old_json,"rewind did not mutate the pinned anchor node");
    // Durable restart: checkpoint only the A state, then reopen from the archive/checkpoint.
    let rev=h1.checkpoint_now().expect("checkpoint pinned state"); assert!(rev>0);
    drop(h1);
    let t2=ScriptedTransport::new(vec![done("second")]); let mut h2=Host::try_new(config(Some(&d),8_000),deps(t2.clone())).expect("durable host2"); observe(&mut h2,&mut now);
    assert_eq!(h2.recovery_report().expect("recovery report").revision,rev); let a2=h2.harness().resolve("T1").expect("restored A"); h2.resume_recovered(a2).expect("resume A");
    stage(&mut h2,a2,vec![image("data:image/png;base64,PHASE50-RESTART-NEW",false,now,None)],now);
    pump(&mut h2,&t2,&mut now,"go",1);
    let restarted=t2.requests(); assert_eq!(restarted.len(),1); assert_wire_has_no_internal_pin(&restarted[0]);
    let rj=serde_json::to_string(&restarted[0].input).unwrap(); assert!(rj.contains("PHASE50-PINNED-KEYFRAME") && rj.contains("PHASE50-UNPINNED-FRAME") && rj.contains("PHASE50-RESTART-NEW"),"restarted request reads archived images plus new suffix: {rj}");
    let head2=restarted_head(&h2,a2); let hist2=history(&h2,head2); let hs=image_parts(&hist2);
    let olda=hs.iter().find(|p|p["image_url"]==json!(urls.0)).expect("pinned survives restart"); assert_eq!(olda["pinned"],json!(true));
    let oldb=hs.iter().find(|p|p["image_url"]==json!(urls.1)).expect("unpinned survives restart"); assert!(oldb.get("pinned").is_none());
    let newp=hs.iter().find(|p|p["image_url"]==json!("data:image/png;base64,PHASE50-RESTART-NEW")).expect("new suffix stored"); assert!(newp.get("pinned").is_none());
    assert!(hist2.iter().any(|i|i.to_string().contains("first")),"restored history retained");
    drop(h2); let _=std::fs::remove_dir_all(&d);
}
fn restarted_head(host:&Host,h:Handle)->i64 { head(host,h) }

#[test]
fn pinned_history_is_protected_in_authorized_compaction_while_unpinned_image_is_dropped() {
    let d=dir("compaction"); let mut now=NOW+20_000;
    let big="B".repeat(8000);
    let t=ScriptedTransport::new(vec![done("first"),done(&big),done("after-compaction")]);
    let mut host=Host::try_new(config(Some(&d),3_800),deps(t.clone())).expect("compaction host"); observe(&mut host,&mut now);
    let h=host.register(0,Ring::Reactor,Rights::ALL,std::sync::Arc::new(trigger("go",None)),now).expect("compaction trigger");
    let pinned_url="data:image/png;base64,PHASE50-COMPACTION-PINNED"; let unpinned_url="data:image/png;base64,PHASE50-COMPACTION-UNPINNED";
    // Round 1 commits the pinned keyframe (with its annotation text).
    stage(&mut host,h,vec![image(pinned_url,true,now,Some("pinned-keyframe-note"))],now);
    pump(&mut host,&t,&mut now,"go",1); assert_eq!(t.requests().len(),1);
    let h1=head(&host,h); let hs=image_parts(&history(&host,h1)); assert!(hs.iter().any(|p|p["image_url"]==json!(pinned_url) && p["pinned"]==json!(true)));
    // Round 2 commits the unpinned frame and a large assistant output.
    stage(&mut host,h,vec![image(unpinned_url,false,now,Some("unpinned-note"))],now);
    pump(&mut host,&t,&mut now,"go",1); assert_eq!(t.requests().len(),2,"both image rounds fit before compaction: {:?}",host.bus().snapshot(0).iter().filter(|e|e.kind==hyperreactor_kernel::obs::EventKind::RoundAborted).map(|e|e.data.clone()).collect::<Vec<_>>());
    let h2=head(&host,h); let hs2=image_parts(&history(&host,h2));
    assert!(hs2.iter().any(|p|p["image_url"]==json!(pinned_url) && p["pinned"]==json!(true)));
    assert!(hs2.iter().any(|p|p["image_url"]==json!(unpinned_url) && p.get("pinned").is_none()));
    // Durable checkpoint + restart: the pinned-aware plan below is computed over
    // the archived/reloaded history, not only over the original in-memory points.
    let rev=host.checkpoint_now().expect("checkpoint two-round history"); drop(host);
    let t2=ScriptedTransport::new(vec![done("after-compaction")]);
    let mut host=Host::try_new(config(Some(&d),3_800),deps(t2.clone())).expect("restart before compaction"); observe(&mut host,&mut now);
    assert_eq!(host.recovery_report().expect("recovery").revision,rev);
    let h=host.harness().resolve("T1").expect("restored compaction trigger"); host.resume_recovered(h).expect("resume restored trigger");
    // Explicitly retarget the restored trigger to its archived prefix so the round carries a visible node id for authorized compaction.
    let principal=host.archive().principal_for(h,Ring::Reactor).expect("restored principal");
    let restored_prefix=host.archive().prefix_for(&principal,h2).expect("restored archived prefix readable");
    assert!(host.kernel_mut().retarget_prompt_from(h,restored_prefix,Some(h2)));
    // Round 3 after restore is over budget. Unauthorized: no request, plan recorded.
    stage(&mut host,h,vec![image("data:image/png;base64,PHASE50-COMPACTION-NEW",false,now,None)],now);
    pump(&mut host,&t2,&mut now,"go",0); assert_eq!(t2.requests().len(),0,"unauthorized over-budget attempt sends nothing after restart");
    let plan=host.compaction_plan(h).cloned().expect("fitting pinned-aware compaction plan");
    let kinds:Vec<StepKind>=plan.steps.iter().map(|s|s.kind).collect();
    assert!(plan.fits() && !plan.steps.is_empty(),"plan fits: {plan:?} kinds={kinds:?}");
    let drop_step=plan.steps.iter().find(|s|s.kind==StepKind::DropImages).expect("unpinned historical image must be droppable");
    let mut edited_text=Vec::new();
    for op in &drop_step.ops { match op { BudgetOp::Keep(_)=>{}, BudgetOp::Edit(_idx,text)=>{ edited_text.push(text.clone()); }, other=>panic!("only keeps plus the unpinned annotated item's Edit may appear in DropImages, got {other:?}"), } }
    assert_eq!(edited_text.len(),1,"exactly one unpinned annotated item is edited: {:?} ops={:?}",edited_text,drop_step.ops);
    assert!(edited_text.iter().all(|text|text.contains("unpinned-note") && text.contains("[images dropped: 1]")),"DropImages targets the unpinned item, never the pinned keyframe item: {edited_text:?}");
    assert!(edited_text.iter().all(|text|!text.contains("pinned-keyframe-note") && !text.contains("PHASE50-COMPACTION-PINNED")),"pinned keyframe is absent from every DropImages edit: {edited_text:?}");
    // Authorized: apply plan and retry same round once.
    host.authorize_compaction(h);
    pump(&mut host,&t2,&mut now,"go",1); assert_eq!(t2.requests().len(),1,"authorized compaction retries once after restart: aborts={:?}",host.bus().snapshot(0).iter().filter(|e|e.kind==hyperreactor_kernel::obs::EventKind::RoundAborted).map(|e|e.data.clone()).collect::<Vec<_>>());
    let after_req=t2.requests(); assert_wire_has_no_internal_pin(&after_req[0]);
    let rj=serde_json::to_string(&after_req[0].input).unwrap(); assert!(rj.contains("PHASE50-COMPACTION-PINNED") && rj.contains("[images dropped: 1]"),"next request still carries the pinned keyframe and the unpinned replacement marker: {rj}");
    assert!(!rj.contains(unpinned_url) && rj.contains(pinned_url),"dropped unpinned image is absent while pinned keyframe remains in the retried request");
    let h3=head(&host,h); let after=history(&host,h3); let after_json=serde_json::to_string(&after).unwrap(); let after_parts=image_parts(&after);
    let kept=after_parts.iter().find(|p|p["image_url"]==json!(pinned_url)).expect("pinned keyframe survives compaction"); assert_eq!(kept["pinned"],json!(true),"pinned identity preserved through edited/compacted nodes");
    assert!(!after_json.contains(unpinned_url),"unpinned history image is gone: {after_json}");
    assert!(after_json.contains("[images dropped: 1]") && after_json.contains("pinned-keyframe-note"),"unpinned text note and marker survive; pinned note item left intact: {after_json}");
    assert!(after_parts.iter().all(|p|p["image_url"]!=json!(unpinned_url)),"no unpinned image survives compaction");
    // Old original node remains immutable with pinned metadata and unpinned image.
    let old=image_parts(&history(&host,h1)); assert!(old.iter().any(|p|p["image_url"]==json!(pinned_url) && p["pinned"]==json!(true)));
    drop(host); let _=std::fs::remove_dir_all(&d);
}
