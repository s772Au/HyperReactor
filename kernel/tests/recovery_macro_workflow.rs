//! P08 r6: real scripted-model delegated tg grants/revokes and macro lifecycle
//! workflows through formal model tool rounds and durable restart.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::ActOp,
    field_acl::FieldAccess,
    contract::{TriggerConfig, Status, config::{BlockKind, BlockSpec, ExternalSpec, RenewMode, RpmClass, SourceKind, TargetKind, Protocol}},
    host::{Host, HostDeps, ManualClock, config::{HostConfig, ArchiveMode, CheckpointMode}, testing::{RecordingDevice, RecordingOutput, scene}},
    macros::Principal,
    security::{Mode as SecurityMode, Policy as SecurityPolicy, Rule},
    transport::{TransportEvent, testing::{ScriptedTransport, Step}},
    triggers::Event,
};
use serde_json::{Value,json};
use std::sync::Arc;
use std::time::Duration;
use std::sync::atomic::{AtomicU64, Ordering};
static BOOT:AtomicU64=AtomicU64::new(0);

const NOW:u64=1_000_000; const LATE:u64=99_000_000_000_000; const MS:u64=1_000;
fn open_policy()->SecurityPolicy{let mut p=SecurityPolicy::default();for r in [Rule::TargetIdentity,Rule::HitTestMissing,Rule::HitTestFailed,Rule::UnidentifiedTarget]{p.set(r,SecurityMode::Off);}p}
fn config(dir:&std::path::Path)->HostConfig{
    let mut c=HostConfig::default(); c.tools.enabled=true; c.concurrency.slots=32;
    c.security.policy=open_policy();
    c.archive.path=Some(dir.join("archive.sqlite").to_string_lossy().into_owned()); c.archive.mode=Some(ArchiveMode::Durable);
    c.checkpoint.mode=CheckpointMode::Durable; c.checkpoint.path=Some(dir.join("state.json").to_string_lossy().into_owned());
    c
}
fn model_trigger(channel:&str,text:&str)->TriggerConfig{
    let mut c=TriggerConfig::default(); c.source.kind=SourceKind::External; c.source.external=Some(ExternalSpec{channel:channel.into()});
    c.target.kind=TargetKind::Llm; c.inference.protocol=Protocol::Functions;
    c.input.blocks=vec![BlockSpec{kind:BlockKind::Text,text:text.into(),..Default::default()}];
    c.limits.max_fires=Some(200); c.limits.expires_at_us=Some(LATE); c.limits.budget.rpm_class=RpmClass::Shared;
    c.lifecycle.renew_mode=RenewMode::Auto; c
}
fn done()->Step{Step::Event(TransportEvent::Completed{usage:None})}
fn tool_script(name:&str,args:Value)->Vec<Step>{vec![Step::Event(TransportEvent::FunctionArgsDone{call_id:format!("{name}-call"),name:name.into(),arguments:args.to_string()}),done()]}
fn tg_script(cmd:&str)->Vec<Step>{tool_script("tg",json!({"cmd":cmd}))}
fn text_script(text:&str)->Vec<Step>{vec![Step::Event(TransportEvent::TextDelta(text.into())),done()]}
fn low_macro(id:&str,version:u32)->Value{
    json!({"id":id,"version":version,"name":format!("workflow {id}"),"description":"real model-defined low-risk macro","owner":"T1","ring":"supervisor","params":[],"returns":"bool",
        "steps":[{"id":"ret","after":[],"rights":[],"body":{"kind":"return","value":true}}],
        "effects":{"actions":[],"resources":[],"max_effects":0,"allow_high_risk":false},
        "data_scope":{"services":[],"origins":["https://example.com"],"denied_origins":[],"read_only":false},
        "budget":{"max_model_rounds":0,"max_program_calls":0,"max_effects":0,"max_wall_ms":5_000,"max_steps":4},
        "lifetime":{"ttl_ms":600_000,"max_invocations":100},"required_rights":[]})
}
fn high_macro(id:&str,version:u32)->Value{
    json!({"id":id,"version":version,"name":format!("workflow high {id}"),"description":"real model-defined high-risk macro","owner":"T1","ring":"supervisor","params":[],"returns":"bool",
        "steps":[
            {"id":"fill","after":[],"rights":["hid"],"body":{"kind":"effect","op":"fill_at","args":{"x":10,"y":20,"text":"typed"},"resources":["hid"],"high_risk":true}},
            {"id":"ret","after":["fill"],"rights":[],"body":{"kind":"return","value":true}}
        ],
        "effects":{"actions":["fill_at"],"resources":["hid"],"max_effects":1,"allow_high_risk":true},
        "data_scope":{"services":[],"origins":["https://example.com"],"denied_origins":[],"read_only":false},
        "budget":{"max_model_rounds":0,"max_program_calls":0,"max_effects":1,"max_wall_ms":5_000,"max_steps":4},
        "lifetime":{"ttl_ms":600_000,"max_invocations":100},"required_rights":["hid"]})
}
fn define_args(def:Value,grants:&[&str])->Value{json!({"macro":def,"grant":grants})}
fn macro_args(id:&str)->Value{json!({"id":id,"args":[]})}

struct Rig{host:Host,device:Arc<RecordingDevice>,transport:ScriptedTransport,now:u64}
impl Rig{
    fn open(dir:&std::path::Path,triggers:&[(Ring,TriggerConfig)],scripts:Vec<Vec<Step>>)->Self{Self::try_open(dir,triggers,scripts).expect("open workflow Host")}
    fn try_open(dir:&std::path::Path,triggers:&[(Ring,TriggerConfig)],scripts:Vec<Vec<Step>>)->Result<Self,String>{
        let device=Arc::new(RecordingDevice::new(scene("https://example.com/workflow",1,1)));
        let output=Arc::new(RecordingOutput::new()); let transport=ScriptedTransport::new(scripts);
        let clock=Arc::new(ManualClock::new(NOW)); let mut deps=HostDeps::new(device.clone()); deps.output=output; deps.model=Some(Arc::new(transport.clone())); deps.clock=clock.clone();
        let mut host=Host::try_new(config(dir),deps).map_err(|e|e.to_string())?;
        if host.recovery_report().is_none(){
            for (slot,(ring,tc)) in triggers.iter().enumerate(){ let h=host.register(slot,*ring,Rights::ALL,Arc::new(tc.clone()),NOW).map_err(|e|e.to_string())?; for op in ["@read","@text","new","renew","copy","reincarnate"] { host.allow_root(h,h,op).map_err(|e|e.to_string())?; } }
        }
        let recovered=host.recovery_report().is_some(); let boot=BOOT.fetch_add(1,Ordering::SeqCst); let now=if recovered{NOW+(boot+1)*10_000_000}else{NOW}; let mut rig=Self{host,device,transport,now}; rig.observe(); Ok(rig)
    }
    fn step(&mut self){self.host.step(self.now);self.now+=MS;}
    fn until(&mut self,mut done:impl FnMut(&Self)->bool)->bool{for _ in 0..5000{self.step();if done(self){return true;}std::thread::sleep(Duration::from_micros(200));}false}
    fn observe(&mut self){assert!(self.until(|r|r.host.scene().observed),"scene observed");}
    fn settle(&mut self){
        assert!(self.until(|r|r.host.rounds().is_empty()&&r.host.llm_rounds().is_empty()),"workflow round settled");
        for _ in 0..3 { self.step(); if !self.host.rounds().is_empty()||!self.host.llm_rounds().is_empty(){assert!(self.until(|r|r.host.rounds().is_empty()&&r.host.llm_rounds().is_empty()),"follow-up round settled");} }
    }
    fn deliver_start(&mut self,channel:&str)->usize{let n=self.host.deliver(Event::ExternalChannel{channel:channel.into()},self.now);self.now+=MS;n}
    fn fire(&mut self,channel:&str){let n=self.deliver_start(channel);assert_eq!(n,1,"one round on {channel}");self.settle();}
    // A restored recipe retains its exact prefix. When the test needs a new
    // branch, select fresh input without changing the head or ACL by hand.
    fn fire_new_branch(&mut self, target: Handle) {
        let before = self.host.archive().head(Some(target)).unwrap();
        let config = self.host.kernel().config(target).unwrap();
        let prefix =
            hyperreactor_kernel::host::assembly::prefix_for_host(config, &self.host).unwrap();
        assert!(self.host.kernel_mut().retarget_prompt(target, prefix));
        assert_eq!(self.host.archive().head(Some(target)), Some(before));
        self.fire("op");
        let after = self.host.archive().head(Some(target)).unwrap();
        assert_ne!(
            after, before,
            "only the real model commit moves the archive head"
        );
    }
    fn events(&self,name:&str)->Vec<hyperreactor_kernel::obs::ObsEvent>{self.host.bus().snapshot(0).into_iter().filter(|e|e.kind==hyperreactor_kernel::obs::EventKind::Other(name.into())).collect()}
    fn refused(&self)->Vec<hyperreactor_kernel::obs::ObsEvent>{self.events("intent.refused")}
    fn pub_count(&self)->usize{self.events("macro.published").len()}
    fn finished(&self)->Vec<hyperreactor_kernel::obs::ObsEvent>{self.events("macro.finished")}
}

#[test]
fn scripted_model_tg_delegated_grants_revoke_and_more_generations_survive_restart(){
    let dir=std::env::temp_dir().join(format!("hr-r6-workflow-tg-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let child_cfg=json!({"source":{"kind":"external","external":{"channel":"dyn"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"workflow dynamic child"}]},"lifecycle":{"renew_mode":"auto"}});
    let pub_trigger=(Ring::System,model_trigger("op","operator tg workflows"));
    let mut rig=Rig::open(&dir,&[pub_trigger.clone()],vec![
        tg_script(&format!("new base {child_cfg}")),
        tg_script("copy T2"),
        tg_script("copy T3"),
        tg_script("grant T3 T1 text"),
        tg_script("grant T2 T1 text"),
    ]);
    let t1=rig.host.harness().resolve("T1").unwrap();
    rig.fire("op"); assert!(rig.refused().is_empty(),"tg new accepted: {:?}",rig.refused());
    let t2=rig.host.harness().resolve("T2").expect("tg new created T2");
    for op in ["read","write","new","copy","reincarnate","pause","resume","stop","delete","renew"] { rig.host.allow_root(t1,t2,op).expect("root grants operator authority over dynamic child"); }
    for _ in 0..4 { rig.fire("op"); }
    assert!(rig.refused().is_empty(),"tg copy/grant commands accepted: {:?}",rig.refused());
    let t3=rig.host.harness().resolve("T3").expect("copy created T3 generation"); let t4=rig.host.harness().resolve("T4").expect("second copy created T4");
    assert_eq!(rig.host.kernel().config(t2).unwrap().identity.owner,"T1");
    assert_eq!((t2.slot(),t3.slot(),t4.slot()),(1,2,3),"three dynamic generations use fresh slots");
    assert!(rig.host.harness().has(t3,t1,"text"),"delegated T3 -> T1 text grant exists at checkpoint");
    assert!(rig.host.harness().has(t2,t1,"text"),"reciprocal T2 -> T1 text grant exists");
    let cfg3=rig.host.kernel().config(t3).unwrap().clone(); let cfg4=rig.host.kernel().config(t4).unwrap().clone();
    let rev=rig.host.checkpoint_now().expect("durable checkpoint after tg grants"); assert!(rev>=1);
    let used_t3_before=rig.host.kernel().state(t3).unwrap().fires();
    drop(rig);
    // Process-equivalent reopen #1: paused, no requests until explicit resume.
    let mut rig2=Rig::open(&dir,&[pub_trigger.clone()],vec![text_script("T3 resumed generation"),tg_script("revoke T3 T1 text")]);
    let report=rig2.host.recovery_report().expect("recovered report").clone(); assert!(report.recovered);
    assert!(report.paused_triggers.len()>=4,"T1,T2,T3,T4 all restored paused: {:?}",report.paused_triggers);
    let t3b=rig2.host.harness().resolve("T3").expect("stable T3 handle"); let t2b=rig2.host.harness().resolve("T2").unwrap(); let t4b=rig2.host.harness().resolve("T4").unwrap(); let t1b=rig2.host.harness().resolve("T1").unwrap();
    assert_eq!(rig2.host.kernel().config(t3b).unwrap(),&cfg3); assert_eq!(rig2.host.kernel().config(t4b).unwrap(),&cfg4);
    assert!(rig2.host.harness().has(t3b,t1b,"text"),"grant survives restart");
    assert_eq!(rig2.transport.requests().len(),0,"paused recovery issues no request");
    assert_eq!(rig2.deliver_start("dyn"),0,"paused dynamic delivery ignored"); rig2.step(); assert_eq!(rig2.transport.requests().len(),0);
    rig2.host.resume_recovered(t3b).expect("explicit resume T3"); rig2.fire("dyn");
    assert_eq!(rig2.transport.requests().len(),1,"resumed T3 runs one fresh scripted model round");
    assert!(rig2.host.kernel().state(t3b).unwrap().fires()>used_t3_before,"T3 resumed round increments restored counter");
    assert!(rig2.host.bus().snapshot(0).iter().any(|e|e.kind==hyperreactor_kernel::obs::EventKind::RoundCommitted),"resumed T3 commits on restored prefix");
    rig2.host.resume_recovered(t1b).unwrap(); rig2.fire("op");
    assert_eq!(rig2.transport.requests().len(),2); let used_t1_after_revoke=rig2.host.kernel().state(t1b).unwrap().fires();
    assert!(!rig2.host.harness().has(t3b,t1b,"text"),"scripted tg revoke removed T3 -> T1 grant");
    assert!(rig2.host.harness().has(t2b,t1b,"text"),"other reciprocal grant untouched");
    assert!(rig2.refused().is_empty(),"revoke command accepted: {:?}",rig2.refused());
    assert!(rig2.host.checkpoint_now().is_ok()); drop(rig2);
    // Reopen #2: revoked grant remains revoked, other grant remains, T3 can resume again.
    let mut rig3=Rig::open(&dir,&[pub_trigger],vec![text_script("T3 second recovered round")]);
    let t3c=rig3.host.harness().resolve("T3").expect("T3 survives second restart"); let t2c=rig3.host.harness().resolve("T2").unwrap(); let t1c=rig3.host.harness().resolve("T1").unwrap();
    assert!(!rig3.host.harness().has(t3c,t1c,"text"),"revoked delegated text grant stays revoked across restart");
    assert!(rig3.host.harness().has(t2c,t1c,"text"),"unrelated grant remains across restart");
    assert_eq!(rig3.host.kernel().state(t3c).unwrap().status(),Status::Paused);
    rig3.host.resume_recovered(t3c).unwrap(); rig3.fire("dyn");
    assert_eq!(rig3.transport.requests().len(),1,"T3 runs again on second recovery"); assert!(rig3.host.kernel().state(t3c).unwrap().fires()>used_t3_before);
    assert_eq!(rig3.host.kernel().state(t1c).unwrap().fires(),used_t1_after_revoke,"no duplicate old operator rounds replayed");
    drop(rig3); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn scripted_model_macro_lifecycle_approval_withdrawal_retire_revoke_survive_restart(){
    let dir=std::env::temp_dir().join(format!("hr-r6-workflow-macro-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let pub_trigger=(Ring::System,model_trigger("pub","publisher model"));
    let use_trigger=(Ring::Reactor,model_trigger("use","consumer model"));
    let mut rig=Rig::open(&dir,&[pub_trigger.clone(),use_trigger.clone()],vec![
        tool_script("define",define_args(high_macro("m1",1),&["T2"])),
        tool_script("macro",macro_args("m1")),
        tool_script("define",define_args(high_macro("m2",1),&["T2"])),
        tool_script("define",define_args(low_macro("m3",1),&["T2"])),
        tool_script("define",define_args(low_macro("m4",1),&["T2"])),
        tool_script("macro",macro_args("m2")),
        tool_script("macro",macro_args("m3")),
        tool_script("macro",macro_args("m4")),
    ]);
    let t1=rig.host.harness().resolve("T1").unwrap(); let t2=rig.host.harness().resolve("T2").unwrap();
    // Trusted host authorizes the Ring 0 publisher as approver; high-risk macros are
    // then really published by the model define tool rounds.
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t1),true),"host authorizes Ring 0 approver");
    rig.fire("pub"); assert_eq!(rig.pub_count(),1,"model define published m1 high-risk; refused={:?}",rig.refused());
    rig.fire("use"); assert_eq!(rig.finished().len(),1,"m1 invoked through model macro tool"); assert_eq!(rig.finished()[0].data["kind"],"returned");
    assert_eq!(rig.device.acts().len(),1,"high-risk fill reached real recording device once"); assert_eq!(rig.device.acts()[0].op,ActOp::Fill);
    rig.fire("pub"); assert_eq!(rig.pub_count(),2,"model define published m2"); rig.fire("pub"); assert_eq!(rig.pub_count(),3,"model define published m3"); rig.fire("pub"); assert_eq!(rig.pub_count(),4,"model define published m4");
    assert!(rig.refused().is_empty(),"all define rounds accepted: {:?}",rig.refused());
    rig.fire("use"); assert_eq!(rig.finished().len(),2,"m2 invoked"); rig.fire("use"); assert_eq!(rig.finished().len(),3,"m3 invoked"); rig.fire("use"); assert_eq!(rig.finished().len(),4,"m4 invoked");
    for (id,version) in [("m1",1),("m2",1),("m3",1),("m4",1)]{assert!(rig.host.macro_runner().get(id,version).is_some(),"published {id} exists");}
    assert!(!rig.host.macro_runner().get("m1",1).unwrap().is_approval_revoked()); assert!(!rig.host.macro_runner().get("m2",1).unwrap().is_approval_revoked());
    assert_eq!(rig.device.acts().len(),2,"m1 and m2 high-risk fills + no effect m3/m4");
    // Real lifecycle transitions through trusted host APIs (never by editing a checkpoint flag):
    // withdraw approval (releases the high-risk permission), retire m2, revoke only m3 use grant.
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t1),false),"host withdraws approval");
    assert!(rig.host.macro_runner().get("m1",1).unwrap().is_approval_revoked() && rig.host.macro_runner().get("m2",1).unwrap().is_approval_revoked(),"withdrawal revokes published high-risk approvals");
    rig.host.macro_runner_mut().retire(None,"m2",1,rig.now).expect("host retires m2"); assert!(rig.host.macro_runner().get("m2",1).unwrap().is_retired());
    let grant=rig.host.macro_runner().grants().list(Principal::Trigger(t2),"m3",1); assert_eq!(grant.len(),1,"m3 host grant exists");
    let gid=grant[0].id; let revoked_sub=rig.host.macro_runner_mut().grants_mut().revoke(Principal::Host,gid).expect("host revokes m3 use grant"); assert!(!revoked_sub.is_empty(),"revocation cascades to m3 grant");
    assert!(rig.host.macro_runner().grants().list(Principal::Trigger(t2),"m3",1).is_empty(),"revoked grant no longer live");
    assert!(!rig.host.macro_runner().grants().list(Principal::Trigger(t2),"m4",1).is_empty(),"m4 grant still live");
    assert!(rig.host.checkpoint_now().is_ok()); drop(rig);
    // Reopen: revoked/failed paths stay refused; unrelated m4 still works; no reapproval silently restored.
    let mut rig2=Rig::open(&dir,&[pub_trigger,use_trigger],vec![
        tool_script("macro",macro_args("m1")),
        tool_script("macro",macro_args("m2")),
        tool_script("macro",macro_args("m3")),
        tool_script("macro",macro_args("m4")),
        tool_script("define",define_args(high_macro("m6",1),&["T2"])),
    ]);
    assert!(rig2.host.macro_runner().get("m1",1).unwrap().is_approval_revoked(),"approval withdrawal persists");
    assert!(rig2.host.macro_runner().get("m2",1).unwrap().is_retired(),"retirement persists");
    assert!(rig2.host.macro_runner().grants().list(Principal::Trigger(t2),"m3",1).is_empty(),"grant revocation persists");
    let freshly_published=rig2.pub_count(); assert_eq!(freshly_published,0,"fresh Host event ring has no replayed publish events");
    assert_eq!(rig2.transport.requests().len(),0,"paused recovered workflow issues no requests");
    let t2b=rig2.host.harness().resolve("T2").unwrap(); assert_eq!(rig2.host.kernel().state(t2b).unwrap().status(),Status::Paused); rig2.host.resume_recovered(t2b).unwrap();
    let acts_before=rig2.device.acts().len(); let fin_before=rig2.finished().len();
    rig2.fire("use"); rig2.fire("use"); rig2.fire("use");
    assert_eq!(rig2.finished().len(),fin_before,"approval-revoked/retired/no-grant macros finish nothing");
    assert_eq!(rig2.device.acts().len(),acts_before,"refused paths execute no device effect");
    let reasons=rig2.refused(); let txt=reasons.iter().map(|e|e.data.to_string()).collect::<Vec<_>>().join("\n");
    assert!(txt.contains("approval for macro m1 v1 was revoked"),"m1 refusal is real ApprovalRevoked: {txt}");
    assert!(txt.contains("unknown macro `m2`")||txt.contains("retired"),"m2 refusal is retired/unknown after restart: {txt}");
    assert!(txt.contains("use grant")||txt.contains("no live use grant"),"m3 refusal is missing live use grant: {txt}");
    rig2.fire("use"); assert_eq!(rig2.finished().len(),fin_before+1,"m4 unaffected and returns after restart"); assert_eq!(rig2.finished().last().unwrap().data["kind"],"returned");
    assert_eq!(rig2.refused().len(),reasons.len(),"m4 accepted adds no refusal");
    // T1 recovered paused; no approval survives restart, so a new high-risk define is refused.
    let t1b=rig2.host.harness().resolve("T1").unwrap(); assert_eq!(rig2.host.kernel().state(t1b).unwrap().status(),Status::Paused); rig2.host.resume_recovered(t1b).unwrap();
    rig2.fire("pub"); assert_eq!(rig2.pub_count(),freshly_published,"unapproved new high-risk define refused after restart, no m6 publication");
    assert!(rig2.host.macro_runner().get("m6",1).is_none(),"refused m6 is not silently registered"); assert!(rig2.refused().len()>reasons.len());
    // Final idempotence checkpoint and third open do not resurrect any refused path.
    assert!(rig2.host.checkpoint_now().is_ok()); drop(rig2);
    let rig3=Rig::open(&dir,&[],vec![]); let t2c=rig3.host.harness().resolve("T2").unwrap();
    assert!(rig3.host.macro_runner().grants().list(Principal::Trigger(t2c),"m3",1).is_empty(),"still no m3 grant after another restart");
    assert!(!rig3.host.macro_runner().grants().list(Principal::Trigger(t2c),"m4",1).is_empty(),"m4 grant remains after another restart");
    assert!(rig3.host.macro_runner().get("m1",1).unwrap().is_approval_revoked() && rig3.host.macro_runner().get("m2",1).unwrap().is_retired());
    drop(rig3); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn plain_resume_without_retarget_retains_the_parent_chain() {
    let dir = std::env::temp_dir().join(format!("hr-resume-prefix-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let trigger = (Ring::System, model_trigger("op", "continue restored input"));
    let mut rig = Rig::open(&dir, &[trigger], vec![text_script("before-checkpoint")]);
    rig.fire("op");
    let target = rig.host.harness().resolve("T1").unwrap();
    let before = rig.host.archive().head(Some(target)).unwrap();
    let root = rig.host.archive().branch_root(before).unwrap();
    rig.host.checkpoint_now().unwrap();
    drop(rig);

    let mut rig = Rig::open(&dir, &[], vec![text_script("after-checkpoint")]);
    let restored = rig.host.harness().resolve("T1").unwrap();
    assert_eq!(rig.host.archive().head(Some(restored)), Some(before));
    rig.host.resume_recovered(restored).unwrap();
    rig.fire("op");
    let after = rig.host.archive().head(Some(restored)).unwrap();
    assert_ne!(after, before);
    assert_eq!(rig.host.archive().branch_root(after).unwrap(), root);
    let prefix = rig.host.archive().prefix(after).unwrap();
    for marker in ["before-checkpoint", "after-checkpoint"] {
        assert!(prefix.items().any(|item| item.to_string().contains(marker)));
    }
    drop(rig);
    let _ = std::fs::remove_dir_all(&dir);
}

fn archive_reader_can_read(rig:&Rig, reader:Handle, node:i64)->bool{archive_reader_with_ring_can_read(rig,reader,Ring::Reactor,node)}
fn archive_reader_with_ring_can_read(rig:&Rig, reader:Handle, ring:Ring, node:i64)->bool{
    if !rig.host.archive().reaches(reader,ring,node,hyperreactor_kernel::history::Verb::Read).unwrap_or(false){return false;}
    let Ok(conn)=rig.host.archive().open_connection() else {return false;};
    let Some(principal)=rig.host.archive().principal_for(reader,ring) else {return false;};
    if !conn.may_read(&principal,node).unwrap_or(false){return false;}
    let cp=node.to_string();
    match conn.select_as(&principal,"SELECT cp FROM items WHERE cp = ?1",&[cp.as_str()]){Ok(rows)=>!rows.is_empty(),Err(_)=>false}
}

#[test]
fn scripted_model_tg_delegated_archive_read_follows_new_branches_and_revoke_is_not_revived(){
    let dir=std::env::temp_dir().join(format!("hr-r7-workflow-read-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let child_cfg=json!({"source":{"kind":"external","external":{"channel":"dyn"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"archive reader child"}]},"lifecycle":{"renew_mode":"auto"}});
    let pub_trigger=(Ring::System,model_trigger("op","operator target lifecycle"));
    let mut rig=Rig::open(&dir,&[pub_trigger.clone()],vec![tg_script(&format!("new base {child_cfg}")),tg_script("copy T2"),tg_script("grant T3 T1 read"),tg_script("grant T2 T1 read")]);
    let t1=rig.host.harness().resolve("T1").unwrap(); rig.fire("op");
    let t2=rig.host.harness().resolve("T2").expect("tg new created T2"); for op in ["read","write","new","copy","reincarnate","pause","resume","stop","delete","renew"]{rig.host.allow_root(t1,t2,op).unwrap();}
    for _ in 0..3{rig.fire("op");} assert!(rig.refused().is_empty(),"tg copy/grant read commands accepted: {:?}",rig.refused());
    let t3=rig.host.harness().resolve("T3").expect("copy created T3");
    let h0=rig.host.archive().head(Some(t1)).expect("T1 initial branch head"); let b0=rig.host.archive().branch_root(h0).unwrap();
    assert!(archive_reader_can_read(&rig,t3,h0),"delegated T3 can read old branch before restart"); assert!(archive_reader_can_read(&rig,t2,h0),"delegated T2 can read old branch before restart");
    assert!(rig.host.harness().has(t3,t1,"read") && rig.host.harness().has(t2,t1,"read"));
    let _prefix0=rig.host.archive().prefix(h0).expect("old prefix materializes");
    let t3_before=rig.host.kernel().state(t3).unwrap().fires();
    assert!(rig.host.checkpoint_now().is_ok()); drop(rig);
    // Simulate an r6 snapshot written before branch metadata existed: strip the optional field and reseal. Restore must derive each row branch from its live SQL grant id, not from the current head.
    let raw=std::fs::read_to_string(dir.join("state.json")).unwrap();
    let mut envelope:hyperreactor_kernel::checkpoint::CheckpointEnvelope=serde_json::from_str(&raw).unwrap();
    let mut stripped=0; for entry in &mut envelope.payload.host.archive_acl { if entry.branch.take().is_some(){stripped+=1;} } assert!(stripped>=4,"r7 checkpoint had branch metadata to strip: {stripped}");
    envelope.checksum=hyperreactor_kernel::checkpoint::payload_checksum(&envelope.payload).unwrap(); std::fs::write(dir.join("state.json"),serde_json::to_string(&envelope).unwrap()).unwrap();
    // Open #1. T1 resumes, selects fresh input and commits a new root in a scripted round.
    let mut rig2=Rig::open(&dir,&[pub_trigger.clone()],vec![text_script("target commits new branch after restore")]);
    let t1b=rig2.host.harness().resolve("T1").unwrap(); let t3b=rig2.host.harness().resolve("T3").unwrap(); let t2b=rig2.host.harness().resolve("T2").unwrap();
    assert_eq!(rig2.host.kernel().state(t3b).unwrap().status(),Status::Paused);
    assert!(archive_reader_can_read(&rig2,t3b,h0),"delegated read still live on restored old branch before target commit");
    rig2.host.resume_recovered(t1b).unwrap();
    rig2.fire_new_branch(t1b);
    let h1=rig2.host.archive().head(Some(t1b)).expect("T1 new branch head"); let b1=rig2.host.archive().branch_root(h1).unwrap();
    assert_ne!(h1, h0, "new target round committed a new node");
    assert_ne!(b1, b0, "retargeted round opened a new branch root");
    assert!(rig2.host.harness().has(t3b,t1b,"read") && rig2.host.harness().has(t2b,t1b,"read"),"granular lineage carry keeps the live Harness read sources");
    assert!(archive_reader_can_read(&rig2,t3b,h1),"delegated T3 reaches target new branch through real archive ACL/SQL read");
    assert!(archive_reader_can_read(&rig2,t2b,h1),"reciprocal delegated T2 reaches target new branch");
    let prefix1=rig2.host.archive().prefix(h1).expect("new branch prefix materializes through archive prefix"); assert!(!prefix1.items().collect::<Vec<_>>().is_empty(),"new branch prefix is readable/materializable");
    // T3 runs a legal model round after the carry: its own commit must not move T1, and the delegated read remains.
    rig2.host.resume_recovered(t3b).unwrap(); rig2.fire("dyn"); assert_eq!(rig2.transport.requests().len(),2,"T1 fresh round plus T3 resumed model round");
    assert!(rig2.host.kernel().state(t3b).unwrap().fires()>t3_before,"T3 legitimate resumed round increments restored counter");
    assert_eq!(rig2.host.archive().head(Some(t1b)),Some(h1),"T3 round does not move target T1 head");
    assert!(archive_reader_can_read(&rig2,t3b,h1),"delegated read remains usable after reader own round");
    assert!(rig2.host.checkpoint_now().is_ok()); drop(rig2);
    // Open #2 (second restart after new branch): read survives and target commits another branch.
    let mut rig3=Rig::open(&dir,&[pub_trigger.clone()],vec![text_script("target commits yet another branch after second restore")]);
    let t1c=rig3.host.harness().resolve("T1").unwrap(); let t3c=rig3.host.harness().resolve("T3").unwrap(); let t2c=rig3.host.harness().resolve("T2").unwrap();
    assert_eq!(rig3.host.archive().head(Some(t1c)),Some(h1),"saved new branch head restored");
    assert!(archive_reader_can_read(&rig3,t3c,h1),"delegated read survives the second restart"); assert!(archive_reader_can_read(&rig3,t2c,h1));
    rig3.host.resume_recovered(t1c).unwrap();
    rig3.fire_new_branch(t1c);
    let h2=rig3.host.archive().head(Some(t1c)).expect("second carried target head"); let b2=rig3.host.archive().branch_root(h2).unwrap(); assert_ne!(b2,b1,"target opens a further branch root");
    assert!(archive_reader_can_read(&rig3,t3c,h2),"delegated T3 reaches second carried branch"); assert!(archive_reader_can_read(&rig3,t2c,h2));
    assert!(rig3.host.checkpoint_now().is_ok()); drop(rig3);
    // Open #3. Real model tg revoke removes T3 source; target commits another branch and revoke persists across restart.
    let mut rig4=Rig::open(&dir,&[pub_trigger.clone()],vec![tg_script("revoke T3 T1 read"),text_script("target commits branch after explicit revoke")]);
    let t1d=rig4.host.harness().resolve("T1").unwrap(); let t3d=rig4.host.harness().resolve("T3").unwrap(); let t2d=rig4.host.harness().resolve("T2").unwrap();
    assert!(archive_reader_can_read(&rig4,t3d,h2),"pre-revoke reader remains live before actual revoke");
    rig4.host.resume_recovered(t1d).unwrap(); rig4.fire("op"); assert!(rig4.refused().is_empty(),"tg revoke accepted: {:?}",rig4.refused());
    assert!(!rig4.host.harness().has(t3d,t1d,"read"),"real tg revoke withdrew T3 Harness read source");
    assert!(!archive_reader_can_read(&rig4,t3d,h2),"revoked T3 is denied on the previously carried branch immediately");
    assert!(!rig4.host.archive().reaches(t3d,Ring::Reactor,h2,hyperreactor_kernel::history::Verb::Read).unwrap(),"archive authority for revoked T3 removed");
    rig4.fire_new_branch(t1d);
    let h3 = rig4
        .host
        .archive()
        .head(Some(t1d))
        .expect("target head after revoke and another branch");
    let b3 = rig4.host.archive().branch_root(h3).unwrap();
    assert_ne!(b3, b2, "target opened another branch post-revoke");
    assert!(!archive_reader_can_read(&rig4,t3d,h3),"revoked T3 is not reissued on a post-revoke new target branch");
    assert!(archive_reader_can_read(&rig4,t2d,h3),"unrelated delegated T2 still reaches target new branch post-revoke");
    assert!(rig4.host.checkpoint_now().is_ok()); drop(rig4);
    // Open #4 (restart after revoke + post-revoke branch): revoked stays denied; target commits again after restart.
    let mut rig5=Rig::open(&dir,&[pub_trigger],vec![text_script("target commits after restart of revoked ledger")]);
    let t1e=rig5.host.harness().resolve("T1").unwrap(); let t3e=rig5.host.harness().resolve("T3").unwrap(); let t2e=rig5.host.harness().resolve("T2").unwrap();
    assert!(!rig5.host.harness().has(t3e,t1e,"read"),"T3 revoked read is still absent after restart");
    assert!(!archive_reader_can_read(&rig5,t3e,h3),"revoked T3 still denied after restart on saved carried branch");
    assert!(rig5.host.harness().has(t2e,t1e,"read") && archive_reader_can_read(&rig5,t2e,h3),"unrelated T2 survives restart");
    rig5.host.resume_recovered(t1e).unwrap();
    rig5.fire_new_branch(t1e);
    let h4 = rig5.host.archive().head(Some(t1e)).unwrap();
    let b4 = rig5.host.archive().branch_root(h4).unwrap();
    assert_ne!(b4, b3);
    assert!(!archive_reader_can_read(&rig5,t3e,h4),"revoked T3 is not resurrected by another target branch after restart");
    assert!(archive_reader_can_read(&rig5,t2e,h4),"unrelated T2 carried to newest branch after restart");
    assert!(rig5.host.checkpoint_now().is_ok()); drop(rig5); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn scripted_model_tg_delegated_archive_read_old_generation_is_not_carried_or_revived(){
    let dir=std::env::temp_dir().join(format!("hr-r7-workflow-oldgen-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let child_cfg=json!({"source":{"kind":"external","external":{"channel":"dyn"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"old generation reader"}]},"lifecycle":{"renew_mode":"auto"}});
    let pub_trigger=(Ring::System,model_trigger("op","operator target old-gen lifecycle"));
    let mut rig=Rig::open(&dir,&[pub_trigger.clone()],vec![tg_script(&format!("new base {child_cfg}")),tg_script("grant T2 T1 read"),tg_script("reincarnate T2 {\"limits\":{\"max_fires\":5}}")]);
    let t1=rig.host.harness().resolve("T1").unwrap(); rig.fire("op");
    let t2old=rig.host.harness().resolve("T2").expect("old T2 generation"); for op in ["read","write","new","copy","reincarnate","pause","resume","stop","delete","renew"]{rig.host.allow_root(t1,t2old,op).unwrap();}
    rig.fire("op"); assert!(rig.refused().is_empty(),"delegated read grant accepted: {:?}",rig.refused());
    let h0=rig.host.archive().head(Some(t1)).expect("T1 initial head"); let b0=rig.host.archive().branch_root(h0).unwrap(); assert!(archive_reader_can_read(&rig,t2old,h0),"old generation is genuinely delegated read before reincarnation");
    rig.fire("op"); assert!(rig.refused().is_empty(),"reincarnate accepted: {:?}",rig.refused());
    let t2new=rig.host.harness().resolve("T2.2").expect("reincarnated T2.2 generation"); assert_ne!(t2new,t2old,"old and new generations are distinct handles");
    assert!(!rig.host.harness().has(t2new,t1,"read"),"delegated read grant belongs to old generation, not T2.2");
    // The old generation is out of service, so its own delegated read is no longer reachable and never carried.
    assert!(!archive_reader_can_read(&rig,t2old,h0),"retired old generation loses its delegated read");
    assert!(!rig.host.harness().has(t2old,t1,"read"),"old generation Harness read source revoked with retirement");
    assert!(rig.host.checkpoint_now().is_ok()); let orev=rig.host.checkpoint_revision(); drop(rig);
    // T1 starts a new branch after restart. Neither generation of T2 may inherit its read.
    let mut rig2=Rig::open(&dir,&[pub_trigger.clone()],vec![text_script("target commits new branch after old-gen restart")]);
    let t1b=rig2.host.harness().resolve("T1").unwrap(); let t2nb=rig2.host.harness().resolve("T2.2").expect("T2.2 survives restart");
    rig2.host.resume_recovered(t1b).unwrap();
    rig2.fire_new_branch(t1b);
    let h1 = rig2.host.archive().head(Some(t1b)).unwrap();
    let b1 = rig2.host.archive().branch_root(h1).unwrap();
    assert_ne!(b1, b0, "restored target opened a new branch root");
    assert!(!rig2.host.harness().has(t2nb,t1b,"read"),"T2.2 has no inherited read after restart");
    assert!(!archive_reader_can_read(&rig2,t2nb,h1),"T2.2 denied on target new branch");
    assert!(!rig2.host.archive().reaches(t2old,Ring::Reactor,h1,hyperreactor_kernel::history::Verb::Read).unwrap(),"old generation is not carried onto target new branch");
    assert!(rig2.host.archive().prefix(h1).is_ok() && rig2.host.checkpoint_revision()>orev);
    assert!(rig2.host.checkpoint_now().is_ok()); drop(rig2);
    // Another restart and another new branch: still denied, no revival of old generation.
    let mut rig3=Rig::open(&dir,&[pub_trigger],vec![text_script("target commits again after old-gen second restart")]);
    let t1c=rig3.host.harness().resolve("T1").unwrap(); let t2nc=rig3.host.harness().resolve("T2.2").unwrap();
    rig3.host.resume_recovered(t1c).unwrap();
    rig3.fire_new_branch(t1c);
    let h2 = rig3.host.archive().head(Some(t1c)).unwrap();
    let b2 = rig3.host.archive().branch_root(h2).unwrap();
    assert_ne!(b2, b1);
    assert!(!archive_reader_can_read(&rig3,t2nc,h2),"T2.2 denied after second restart and newest branch");
    assert!(!rig3.host.archive().reaches(t2old,Ring::Reactor,h2,hyperreactor_kernel::history::Verb::Read).unwrap(),"old generation not resurrected on newest branch");
    drop(rig3); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn scripted_model_tg_delegated_archive_read_expired_reader_is_not_carried_or_revived(){
    let dir=std::env::temp_dir().join(format!("hr-r7-workflow-expired-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let child_cfg=json!({"source":{"kind":"external","external":{"channel":"dyn"}},"limits":{"max_fires":1,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"expiring reader"}]},"lifecycle":{"renew_mode":"auto"}});
    let pub_trigger=(Ring::System,model_trigger("op","operator target expiry lifecycle"));
    let mut rig=Rig::open(&dir,&[pub_trigger.clone()],vec![tg_script(&format!("new base {child_cfg}")),tg_script("grant T2 T1 read"),text_script("reader consumes its only fire")]);
    let t1=rig.host.harness().resolve("T1").unwrap(); rig.fire("op");
    let t2=rig.host.harness().resolve("T2").expect("expiring T2"); for op in ["read","write","new","copy","reincarnate","pause","resume","stop","delete","renew"]{rig.host.allow_root(t1,t2,op).unwrap();}
    rig.fire("op"); assert!(rig.refused().is_empty(),"delegated read grant accepted: {:?}",rig.refused());
    let h0=rig.host.archive().head(Some(t1)).expect("T1 initial head"); let b0=rig.host.archive().branch_root(h0).unwrap(); assert!(archive_reader_can_read(&rig,t2,h0),"reader genuinely reads before expiry");
    rig.host.deliver(Event::ExternalChannel{channel:"dyn".into()},rig.now); rig.host.step(rig.now+1_000); rig.now+=1_000; rig.settle();
    let st=rig.host.kernel().state(t2).unwrap().status(); assert!(matches!(st,Status::Exhausted|Status::Expired|Status::Revoked),"max_fires=1 made reader terminal, got {st:?}");
    assert!(rig.host.harness().resolve("T2").is_err(),"expired terminal handle is not in service");
    assert!(!archive_reader_can_read(&rig,t2,h0),"expired reader archive rows are revoked on reconciliation, not just skipped on new branches");
    assert!(rig.host.checkpoint_now().is_ok()); drop(rig);
    // Explicitly start a new branch after restart to exercise the expired grant.
    let mut rig2=Rig::open(&dir,&[pub_trigger.clone()],vec![text_script("target commits new branch after expired-reader restart")]);
    let t1b = rig2.host.harness().resolve("T1").unwrap();
    rig2.host.resume_recovered(t1b).unwrap();
    rig2.fire_new_branch(t1b);
    let h1 = rig2.host.archive().head(Some(t1b)).unwrap();
    let b1 = rig2.host.archive().branch_root(h1).unwrap();
    assert_ne!(b1, b0, "restored target opened a new branch root");
    assert!(!archive_reader_can_read(&rig2,t2,h1),"expired reader is not extended to target new branch");
    assert!(!rig2.host.archive().reaches(t2,Ring::Reactor,h1,hyperreactor_kernel::history::Verb::Read).unwrap(),"expired principal cannot reach the new target branch");
    assert!(rig2.host.checkpoint_now().is_ok()); drop(rig2);
    // Another restart/new branch: expired reader stays denied and is never revived.
    let mut rig3=Rig::open(&dir,&[pub_trigger],vec![text_script("target commits again after expired-reader second restart")]);
    let t1c = rig3.host.harness().resolve("T1").unwrap();
    rig3.host.resume_recovered(t1c).unwrap();
    rig3.fire_new_branch(t1c);
    let h2 = rig3.host.archive().head(Some(t1c)).unwrap();
    let b2 = rig3.host.archive().branch_root(h2).unwrap();
    assert_ne!(b2, b1);
    assert!(!archive_reader_can_read(&rig3,t2,h2),"expired reader not resurrected on newest branch after restart");
    assert!(!rig3.host.archive().reaches(t2,Ring::Reactor,h2,hyperreactor_kernel::history::Verb::Read).unwrap());
    assert!(rig3.host.archive().prefix(h2).is_ok(),"new target prefix still materializes");
    drop(rig3); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn old_snapshot_revoked_field_restricted_successor_reusing_grant_id_is_not_widened_or_revived(){
    use hyperreactor_kernel::history::{Principal as HP, Scope as HS, Verb as HV};
    let dir=std::env::temp_dir().join(format!("hr-r8-field-reuse-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let child_cfg=json!({"source":{"kind":"external","external":{"channel":"dyn"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"archive reader child"}]},"lifecycle":{"renew_mode":"auto"}});
    let pub_trigger=(Ring::System,model_trigger("op","operator target lifecycle"));
    let mut rig=Rig::open(&dir,&[pub_trigger.clone()],vec![tg_script(&format!("new base {child_cfg}")),tg_script("copy T2"),tg_script("copy T3"),tg_script("grant T3 T1 read")]);
    let t1=rig.host.harness().resolve("T1").unwrap(); rig.fire("op");
    let t2=rig.host.harness().resolve("T2").unwrap(); for op in ["read","write","new","copy","reincarnate","pause","resume","stop","delete","renew"]{rig.host.allow_root(t1,t2,op).unwrap();}
    for _ in 0..3{rig.fire("op");} assert!(rig.refused().is_empty(),"setup commands accepted: {:?}",rig.refused());
    let t3=rig.host.harness().resolve("T3").unwrap(); let h0=rig.host.archive().head(Some(t1)).unwrap(); let b0=rig.host.archive().branch_root(h0).unwrap();
    assert!(archive_reader_can_read(&rig,t3,h0),"T3 initially has full delegated read on old branch");
    assert!(rig.host.checkpoint_now().is_ok()); let old_state=std::fs::read(dir.join("state.json")).unwrap();
    let conn=rig.host.archive().open_connection().unwrap(); let gs=conn.all_live_grants().unwrap(); let old:Vec<_>=gs.iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch&&g.fields.is_none()).collect();
    assert_eq!(old.len(),1,"one T3 whole branch grant before snapshot: {:?}",old.iter().map(|g|(g.id,g.node,g.fields.clone())).collect::<Vec<_>>());
    let old_id=old[0].id; let max_id=gs.iter().map(|g|g.id).max().unwrap(); assert_eq!(old_id,max_id,"old delegated grant row must be highest id for SQLite reuse probe"); drop(conn);
    rig.host.withdraw_root(t3,t1,"read"); assert!(!rig.host.harness().has(t3,t1,"read")); assert!(!archive_reader_can_read(&rig,t3,h0),"real revoke deleted whole read");
    let gid=rig.host.archive_mut().grant(&HP::host(),"T3",HV::Read,HS::Branch,h0,Some(&["role"])).unwrap(); assert_eq!(gid,old_id,"SQLite reused deleted old grant id for restricted successor");
    drop(rig); std::fs::write(dir.join("state.json"),&old_state).unwrap();
    let mut rig2=Rig::open(&dir,&[pub_trigger.clone()],vec![text_script("target commits new branch after old snapshot")]);
    let t1r=rig2.host.harness().resolve("T1").unwrap(); let t3r=rig2.host.harness().resolve("T3").unwrap();
    assert!(!rig2.host.harness().has(t3r,t1r,"read"),"old snapshot must not revive revoked Harness read when only field-restricted successor exists");
    assert!(!archive_reader_can_read(&rig2,t3r,h0),"old branch is only field-restricted after restore, not full read");
    let ring=Ring::Reactor; let p=rig2.host.archive().principal_for(t3r,ring).unwrap(); let conn=rig2.host.archive().open_connection().unwrap(); assert!(!conn.may_read(&p,h0).unwrap(),"restricted successor must not be treated as full may_read"); assert!(conn.authorized(&p,HV::Read).unwrap().contains(&h0),"field-restricted projection still reaches its allowed branch");
    let rows:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch).map(|g|(g.id,g.node,g.fields)).collect(); assert_eq!(rows.len(),1); assert_eq!(rows[0].0,old_id); assert_eq!(rows[0].2,Some(FieldAccess::from_legacy(vec!["role".to_string()]))); drop(conn);
    rig2.host.resume_recovered(t1r).unwrap();
    rig2.fire_new_branch(t1r);
    let h1 = rig2.host.archive().head(Some(t1r)).unwrap();
    let b1 = rig2.host.archive().branch_root(h1).unwrap();
    assert_ne!(b1, b0, "restored target opened a new branch root");
    assert!(!rig2.host.harness().has(t3r,t1r,"read"),"revoked Harness read stays absent after target new branch");
    let conn=rig2.host.archive().open_connection().unwrap(); let rows:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch).map(|g|(g.id,g.node,g.fields)).collect(); drop(conn);
    assert!(rows.iter().all(|(_,node,fields)|*node!=h1 || fields.is_some()),"lineage carry must not create a whole-field Read on new branch from field-restricted successor: {rows:?}");
    assert_eq!(rows.len(),1,"no new T3 read row created from reused-id successor: {rows:?}"); assert_eq!(rows[0].0,old_id); assert_eq!(rows[0].2,Some(FieldAccess::from_legacy(vec!["role".to_string()])));
    assert!(!archive_reader_can_read(&rig2,t3r,h1),"SECURITY: field restriction must not widen to full branch read");
    assert!(rig2.host.checkpoint_now().is_ok()); drop(rig2);
    let rig3=Rig::open(&dir,&[],vec![]); let t1s=rig3.host.harness().resolve("T1").unwrap(); let t3s=rig3.host.harness().resolve("T3").unwrap(); assert!(!rig3.host.harness().has(t3s,t1s,"read")); assert!(!archive_reader_can_read(&rig3,t3s,h1),"restriction remains after another restart");
    let conn=rig3.host.archive().open_connection().unwrap(); let rows:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch).map(|g|(g.id,g.node,g.fields)).collect(); drop(conn); assert_eq!(rows.len(),1); assert_eq!(rows[0].2,Some(FieldAccess::from_legacy(vec!["role".to_string()])));
    drop(rig3); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn scripted_model_tg_delegated_archive_read_carries_p05_credentials_and_lowering_persists(){
    use hyperreactor_kernel::history::{ContentClass, Verb};
    let dir=std::env::temp_dir().join(format!("hr-r8-workflow-p05-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let child_cfg=json!({"source":{"kind":"external","external":{"channel":"dyn"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"P05 archive reader child"}]},"lifecycle":{"renew_mode":"auto"}});
    let pub_trigger=(Ring::System,model_trigger("op","operator P05 target lifecycle"));
    let mut rig=Rig::open(&dir,&[pub_trigger.clone()],vec![tg_script(&format!("new base {child_cfg}")),tg_script("copy T2"),tg_script("grant T3 T1 read")]);
    let t1=rig.host.harness().resolve("T1").unwrap(); rig.fire("op");
    let t2=rig.host.harness().resolve("T2").unwrap(); for op in ["read","write","new","copy","reincarnate","pause","resume","stop","delete","renew"]{rig.host.allow_root(t1,t2,op).unwrap();}
    rig.fire("op"); rig.fire("op"); assert!(rig.refused().is_empty(),"P05 setup grant accepted: {:?}",rig.refused());
    let t3=rig.host.harness().resolve("T3").unwrap(); let h0=rig.host.archive().head(Some(t1)).unwrap(); let b0=rig.host.archive().branch_root(h0).unwrap();
    let full=ContentClass(ContentClass::SECURITY.bits() | ContentClass::PRIVACY.bits()); let privacy=ContentClass::PRIVACY;
    rig.host.set_clearance(t1,2); rig.host.set_content_classes(t1,full);
    rig.host.set_clearance(t3,2); rig.host.set_content_classes(t3,full);
    rig.host.set_clearance(t2,1); rig.host.set_content_classes(t2,privacy);
    rig.host.label_content(h0,full,ContentClass::NONE).unwrap(); rig.host.archive_mut().label(h0,None,Some(2)).unwrap();
    assert!(archive_reader_can_read(&rig,t3,h0),"delegated T3 with clearance2/security+privacy reads high-class node");
    assert!(!archive_reader_can_read(&rig,t2,h0),"T2 clearance1/privacy cannot read target high-class/security node");
    assert!(archive_reader_with_ring_can_read(&rig,t1,Ring::System,h0),"target T1 own credentials read own high branch"); assert!(rig.host.archive().reaches(t1,Ring::System,h0,Verb::Edit).unwrap());
    let maps=rig.host.harness().checkpoint_export().unwrap(); assert_eq!(maps.clearance.get("T1"),Some(&2)); assert_eq!(maps.classes.as_ref().unwrap().get("T3"),Some(&full)); assert_eq!(maps.classes.as_ref().unwrap().get("T2"),Some(&privacy));
    assert!(rig.host.checkpoint_now().is_ok()); drop(rig);
    let mut rig2=Rig::open(&dir,&[pub_trigger.clone()],vec![text_script("target P05 high branch after restore")]);
    let t1b=rig2.host.harness().resolve("T1").unwrap(); let t3b=rig2.host.harness().resolve("T3").unwrap(); let t2b=rig2.host.harness().resolve("T2").unwrap();
    let p3=rig2.host.archive().principal_for(t3b,Ring::Reactor).unwrap(); assert_eq!((p3.clearance(),p3.allowed_classes()),(2,full),"dynamic high credential restored on Archive side");
    let maps=rig2.host.harness().checkpoint_export().unwrap(); assert_eq!(maps.clearance.get("T1"),Some(&2)); assert_eq!(maps.classes.as_ref().unwrap().get("T1"),Some(&full)); assert_eq!(maps.clearance.get("T2"),Some(&1)); assert_eq!(maps.classes.as_ref().unwrap().get("T2"),Some(&privacy));
    assert!(archive_reader_can_read(&rig2,t3b,h0),"restored high T3 still reads old P05 branch"); assert!(!archive_reader_can_read(&rig2,t2b,h0),"lower T2 still denied old P05 branch");
    rig2.host.resume_recovered(t1b).unwrap();
    rig2.fire_new_branch(t1b);
    let h1 = rig2.host.archive().head(Some(t1b)).unwrap();
    let b1 = rig2.host.archive().branch_root(h1).unwrap();
    assert_ne!(b1, b0, "restored T1 opened new branch");
    rig2.host.label_content(h1,full,ContentClass::NONE).unwrap(); rig2.host.archive_mut().label(h1,None,Some(2)).unwrap();
    assert!(archive_reader_can_read(&rig2,t3b,h1),"delegated read carries to new P05 branch under restored high credentials"); assert!(!archive_reader_can_read(&rig2,t2b,h1),"T2 remains denied by lower clearance/classes");
    assert!(archive_reader_with_ring_can_read(&rig2,t1b,Ring::System,h1) && rig2.host.archive().reaches(t1b,Ring::System,h1,Verb::Edit).unwrap(),"own-branch carry restores target T1 read/edit on P05 branch");
    rig2.host.set_content_classes(t3b,privacy); let p3low=rig2.host.archive().principal_for(t3b,Ring::Reactor).unwrap(); assert_eq!(p3low.allowed_classes(),privacy);
    assert!(!archive_reader_can_read(&rig2,t3b,h1),"removing security class denies P05 security+privacy branch immediately");
    let maps=rig2.host.harness().checkpoint_export().unwrap(); assert_eq!(maps.classes.as_ref().unwrap().get("T3"),Some(&privacy),"dual Harness side saw class removal");
    assert!(rig2.host.checkpoint_now().is_ok()); drop(rig2);
    let mut rig3=Rig::open(&dir,&[pub_trigger.clone()],vec![text_script("target P05 branch after class-removal restart")]);
    let t1c=rig3.host.harness().resolve("T1").unwrap(); let t3c=rig3.host.harness().resolve("T3").unwrap(); let p3=rig3.host.archive().principal_for(t3c,Ring::Reactor).unwrap(); assert_eq!(p3.allowed_classes(),privacy,"removed class stays removed after restart");
    assert!(!archive_reader_can_read(&rig3,t3c,h1),"T3 remains denied old high branch after class-removal restart"); assert!(archive_reader_with_ring_can_read(&rig3,t1c,Ring::System,h1),"T1 high credential unaffected");
    rig3.host.resume_recovered(t1c).unwrap();
    rig3.fire_new_branch(t1c);
    let h2 = rig3.host.archive().head(Some(t1c)).unwrap();
    let b2 = rig3.host.archive().branch_root(h2).unwrap();
    assert_ne!(b2, b1);
    rig3.host
        .label_content(h2, full, ContentClass::NONE)
        .unwrap();
    rig3.host.archive_mut().label(h2, None, Some(2)).unwrap();
    assert!(!archive_reader_can_read(&rig3,t3c,h2),"class-removed T3 does not get whole read carried to new high branch");
    let conn=rig3.host.archive().open_connection().unwrap(); assert!(conn.all_live_grants().unwrap().iter().all(|g|!(g.holder=="T3" && g.verb==Verb::Read && g.node==h2)),"no whole T3 Read row carried for lowered classes"); drop(conn);
    rig3.host.set_content_classes(t3c,full); rig3.host.set_clearance(t3c,1); let p3low=rig3.host.archive().principal_for(t3c,Ring::Reactor).unwrap(); assert_eq!((p3low.clearance(),p3low.allowed_classes()),(1,full));
    assert!(!archive_reader_can_read(&rig3,t3c,h2),"lowered clearance1 denies clearance2 P05 branch even with all classes");
    assert!(rig3.host.checkpoint_now().is_ok()); drop(rig3);
    let mut rig4=Rig::open(&dir,&[pub_trigger],vec![text_script("target P05 branch after clearance-lowering restart")]);
    let t1d=rig4.host.harness().resolve("T1").unwrap(); let t3d=rig4.host.harness().resolve("T3").unwrap(); let p3=rig4.host.archive().principal_for(t3d,Ring::Reactor).unwrap(); assert_eq!((p3.clearance(),p3.allowed_classes()),(1,full),"lowered clearance persists after restart");
    rig4.host.resume_recovered(t1d).unwrap();
    rig4.fire_new_branch(t1d);
    let h3 = rig4.host.archive().head(Some(t1d)).unwrap();
    let b3 = rig4.host.archive().branch_root(h3).unwrap();
    assert_ne!(b3, b2);
    rig4.host
        .label_content(h3, full, ContentClass::NONE)
        .unwrap();
    rig4.host.archive_mut().label(h3, None, Some(2)).unwrap();
    assert!(!archive_reader_can_read(&rig4,t3d,h3),"lowered-clearance T3 cannot read new high branch and gets no usable carry");
    let conn=rig4.host.archive().open_connection().unwrap(); assert!(conn.all_live_grants().unwrap().iter().all(|g|!(g.holder=="T3" && g.verb==Verb::Read && g.node==h3)),"lowered-clearance T3 gets no whole Read row on newest branch"); drop(conn);
    assert!(archive_reader_with_ring_can_read(&rig4,t1d,Ring::System,h3),"T1 own high credential remains across repeated recovery branches");
    drop(rig4); let _=std::fs::remove_dir_all(&dir);
}

fn downgrade_checkpoint_to_pre_r8(dir:&std::path::Path)->usize{
    let path=dir.join("state.json"); let raw=std::fs::read_to_string(&path).unwrap();
    let mut env:hyperreactor_kernel::checkpoint::CheckpointEnvelope=serde_json::from_str(&raw).unwrap();
    env.payload.harness.classes=None; env.payload.host.archive_identities=None;
    let mut cleared=0; for entry in &mut env.payload.host.archive_acl { if entry.fingerprint.take().is_some(){cleared+=1;} }
    assert!(cleared>0,"pre-r8 fixture had fingerprints to remove");
    env.checksum=hyperreactor_kernel::checkpoint::payload_checksum(&env.payload).unwrap(); std::fs::write(&path,serde_json::to_string(&env).unwrap()).unwrap(); cleared
}

#[test]
fn pre_r8_fingerprintless_legacy_acl_restore_withdraws_source_and_real_revokes_leave_no_whole_rows(){
    use hyperreactor_kernel::history::{Scope as HS, Verb as HV};
    let dir=std::env::temp_dir().join(format!("hr-r9-legacy-acl-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let child_cfg=json!({"source":{"kind":"external","external":{"channel":"dyn"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"legacy archive reader child"}]},"lifecycle":{"renew_mode":"auto"}});
    let pub_trigger=(Ring::System,model_trigger("op","operator target lifecycle"));
    let mut rig=Rig::open(&dir,&[pub_trigger.clone()],vec![tg_script(&format!("new base {child_cfg}")),tg_script("copy T2"),tg_script("copy T3"),tg_script("grant T3 T1 read")]);
    let t1=rig.host.harness().resolve("T1").unwrap(); rig.fire("op"); let t2=rig.host.harness().resolve("T2").unwrap(); for op in ["read","write","new","copy","reincarnate","pause","resume","stop","delete","renew"]{rig.host.allow_root(t1,t2,op).unwrap();}
    for _ in 0..3{rig.fire("op");} assert!(rig.refused().is_empty(),"legacy setup commands accepted: {:?}",rig.refused());
    let t3=rig.host.harness().resolve("T3").unwrap(); let h0=rig.host.archive().head(Some(t1)).unwrap();
    assert!(archive_reader_can_read(&rig,t3,h0),"T3 whole-branch read before pre-r8 snapshot"); assert!(rig.host.checkpoint_now().is_ok());
    let stripped=downgrade_checkpoint_to_pre_r8(&dir); assert!(stripped>=5,"expected legacy r7/r8 ledger entries: {stripped}"); drop(rig);
    let mut rig2=Rig::open(&dir,&[pub_trigger.clone()],vec![tg_script("revoke T3 T1 read")]);
    let t1b=rig2.host.harness().resolve("T1").unwrap(); let t3b=rig2.host.harness().resolve("T3").unwrap();
    let conn=rig2.host.archive().open_connection().unwrap(); let t3branches:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch&&g.fields.is_none()).map(|g|(g.id,g.node)).collect(); drop(conn);
    assert!(!rig2.host.harness().has(t3b,t1b,"read"),"legacy fingerprintless delegated Harness source must not be preserved by current DB reach");
    assert!(t3branches.is_empty(),"legacy exact whole-branch old row is removed by migration/first reconcile: {t3branches:?}");
    assert!(!archive_reader_can_read(&rig2,t3b,h0),"legacy old target branch full read is denied immediately after migration"); assert!(!rig2.host.archive().reaches(t3b,Ring::Reactor,h0,HV::Read).unwrap());
    let p3=rig2.host.archive().principal_for(t3b,Ring::Reactor).unwrap(); let conn=rig2.host.archive().open_connection().unwrap(); assert!(!conn.may_read(&p3,h0).unwrap()); assert!(conn.select_as(&p3,"SELECT json_extract(body,'$.content') AS content FROM items WHERE cp = ?1",&[h0.to_string().as_str()]).unwrap_or_default().is_empty(),"archived body SQL denied for legacy target branch after migration"); drop(conn);
    // The real public withdraw API after migration must leave no whole SQL row and no authority.
    rig2.host.withdraw_root(t3b,t1b,"read"); assert!(!rig2.host.harness().has(t3b,t1b,"read")); assert!(!archive_reader_can_read(&rig2,t3b,h0));
    let conn=rig2.host.archive().open_connection().unwrap(); let t3branches:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch&&g.fields.is_none()).map(|g|(g.id,g.node)).collect(); drop(conn); assert!(t3branches.is_empty(),"withdraw_root after legacy migration leaves no whole branch row: {t3branches:?}");
    // A real scripted-model tg revoke after legacy migration is refused/no-op; authority and rows stay absent.
    rig2.host.resume_recovered(t1b).unwrap(); rig2.fire("op"); assert!(!rig2.host.harness().has(t3b,t1b,"read")); assert!(!archive_reader_can_read(&rig2,t3b,h0));
    let conn=rig2.host.archive().open_connection().unwrap(); let t3branches:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch&&g.fields.is_none()).map(|g|(g.id,g.node)).collect(); drop(conn); assert!(t3branches.is_empty(),"tg revoke path leaves no whole T3 branch row: {t3branches:?}");
    assert!(rig2.host.checkpoint_now().is_ok()); drop(rig2);
    let rig3=Rig::open(&dir,&[],vec![]); let t1c=rig3.host.harness().resolve("T1").unwrap(); let t3c=rig3.host.harness().resolve("T3").unwrap(); assert!(!rig3.host.harness().has(t3c,t1c,"read")); assert!(!archive_reader_can_read(&rig3,t3c,h0),"legacy whole read cannot resurrect after another restart");
    let conn=rig3.host.archive().open_connection().unwrap(); let rows:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch&&g.fields.is_none()).map(|g|(g.id,g.node)).collect(); drop(conn); assert!(rows.is_empty());
    assert!(rig3.host.archive().head(Some(t1c)).unwrap()>=h0,"archive history remains monotonic; only legacy grant authority removed"); drop(rig3); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn pre_r8_legacy_id_reused_by_restricted_successor_is_not_deleted_or_carried(){
    use hyperreactor_kernel::history::{Principal as HP, Scope as HS, Verb as HV};
    let dir=std::env::temp_dir().join(format!("hr-r9-legacy-reuse-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let child_cfg=json!({"source":{"kind":"external","external":{"channel":"dyn"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"legacy reuse reader child"}]},"lifecycle":{"renew_mode":"auto"}});
    let pub_trigger=(Ring::System,model_trigger("op","operator target lifecycle"));
    let mut rig=Rig::open(&dir,&[pub_trigger.clone()],vec![tg_script(&format!("new base {child_cfg}")),tg_script("copy T2"),tg_script("copy T3"),tg_script("grant T3 T1 read")]);
    let t1=rig.host.harness().resolve("T1").unwrap(); rig.fire("op"); let t2=rig.host.harness().resolve("T2").unwrap(); for op in ["read","write","new","copy","reincarnate","pause","resume","stop","delete","renew"]{rig.host.allow_root(t1,t2,op).unwrap();}
    for _ in 0..3{rig.fire("op");} assert!(rig.refused().is_empty());
    let t3=rig.host.harness().resolve("T3").unwrap(); let h0=rig.host.archive().head(Some(t1)).unwrap(); let b0=rig.host.archive().branch_root(h0).unwrap();
    assert!(rig.host.checkpoint_now().is_ok()); let old_state=std::fs::read(dir.join("state.json")).unwrap();
    let conn=rig.host.archive().open_connection().unwrap(); let gs=conn.all_live_grants().unwrap(); let old:Vec<_>=gs.iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch&&g.fields.is_none()).collect(); assert_eq!(old.len(),1); let old_id=old[0].id; drop(conn);
    rig.host.withdraw_root(t3,t1,"read"); assert!(!rig.host.harness().has(t3,t1,"read"));
    let new_id=rig.host.archive_mut().grant(&HP::host(),"T3",HV::Read,HS::Branch,h0,Some(&["role"])).unwrap(); assert_eq!(new_id,old_id,"restricted successor reused old legacy grant id");
    drop(rig); std::fs::write(dir.join("state.json"),&old_state).unwrap(); let stripped=downgrade_checkpoint_to_pre_r8(&dir); assert!(stripped>=4);
    let mut rig2=Rig::open(&dir,&[pub_trigger.clone()],vec![text_script("target commits new branch after legacy reused-id migration")]);
    let t1r=rig2.host.harness().resolve("T1").unwrap(); let t3r=rig2.host.harness().resolve("T3").unwrap();
    assert!(!rig2.host.harness().has(t3r,t1r,"read"),"legacy source withdrawn immediately, not preserved via restricted successor reach");
    let conn=rig2.host.archive().open_connection().unwrap(); let rows:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch).map(|g|(g.id,g.node,g.fields)).collect(); drop(conn);
    assert_eq!(rows,vec![(new_id,b0,Some(FieldAccess::from_legacy(vec!["role".to_string()])))],"restricted successor row is not blindly deleted by legacy migration/revoke: {rows:?}");
    assert!(!archive_reader_can_read(&rig2,t3r,h0),"legacy old whole-branch authority is denied");
    let p=rig2.host.archive().principal_for(t3r,Ring::Reactor).unwrap(); let conn=rig2.host.archive().open_connection().unwrap(); assert!(!conn.may_read(&p,h0).unwrap()); assert!(conn.authorized(&p,HV::Read).unwrap().contains(&h0),"restricted field projection remains independently valid"); drop(conn);
    rig2.host.withdraw_root(t3r,t1r,"read"); let conn=rig2.host.archive().open_connection().unwrap(); let rows:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch).map(|g|(g.id,g.fields)).collect(); drop(conn); assert_eq!(rows,vec![(new_id,Some(FieldAccess::from_legacy(vec!["role".to_string()])))],"real withdraw of old Harness read does not delete independently granted restricted successor");
    rig2.host.resume_recovered(t1r).unwrap();
    rig2.fire_new_branch(t1r);
    let h1 = rig2.host.archive().head(Some(t1r)).unwrap();
    let b1 = rig2.host.archive().branch_root(h1).unwrap();
    assert_ne!(b1, b0);
    let conn=rig2.host.archive().open_connection().unwrap(); let rows:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch).map(|g|(g.id,g.node,g.fields)).collect(); drop(conn);
    assert_eq!(rows,vec![(new_id,b0,Some(FieldAccess::from_legacy(vec!["role".to_string()])))],"legacy id reuse causes neither successor deletion nor whole-field carry to new branch: {rows:?}"); assert!(!archive_reader_can_read(&rig2,t3r,h1),"no whole read on new branch");
    assert!(rig2.host.checkpoint_now().is_ok()); drop(rig2);
    let rig3=Rig::open(&dir,&[],vec![]); let t1s=rig3.host.harness().resolve("T1").unwrap(); let t3s=rig3.host.harness().resolve("T3").unwrap(); assert!(!rig3.host.harness().has(t3s,t1s,"read")); assert!(!archive_reader_can_read(&rig3,t3s,h1));
    let conn=rig3.host.archive().open_connection().unwrap(); let rows:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch).map(|g|(g.id,g.node,g.fields)).collect(); drop(conn); assert_eq!(rows,vec![(new_id,b0,Some(FieldAccess::from_legacy(vec!["role".to_string()])))]);
    drop(rig3); let _=std::fs::remove_dir_all(&dir);
}

fn tamper_delegated_read_fingerprint(dir:&std::path::Path, mode:&str)->usize{
    let path=dir.join("state.json"); let raw=std::fs::read_to_string(&path).unwrap();
    let mut env:hyperreactor_kernel::checkpoint::CheckpointEnvelope=serde_json::from_str(&raw).unwrap();
    let mut changed=0;
    for entry in &mut env.payload.host.archive_acl {
        if entry.kind!="read" || entry.verb!="read" || entry.holder!="T3" {continue;}
        let Some(fp)=entry.fingerprint.as_mut() else {continue;};
        match mode {
            "at" => {fp.at=fp.at.checked_add(777).unwrap(); changed+=1;}
            "fields" => {fp.fields=Some(FieldAccess::from_legacy(vec!["role".to_string()])); changed+=1;}
            "issuer" => {fp.issuer="tampered-issuer".to_string(); changed+=1;}
            "derived_from" => {fp.derived_from=Some(777); changed+=1;}
            other => panic!("unknown tamper mode {other}"),
        }
    }
    assert_eq!(changed,1,"exactly one delegated T3 read ledger entry to tamper in mode {mode}");
    env.checksum=hyperreactor_kernel::checkpoint::payload_checksum(&env.payload).unwrap(); std::fs::write(&path,serde_json::to_string(&env).unwrap()).unwrap(); changed
}

#[test]
fn tampered_fingerprint_fields_are_untrusted_and_real_revokes_leave_no_whole_branch_rows(){
    use hyperreactor_kernel::history::{Scope as HS, Verb as HV};
    for mode in ["at","fields","issuer","derived_from"]{
        let dir=std::env::temp_dir().join(format!("hr-r10-tamper-{}-{mode}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
        let child_cfg=json!({"source":{"kind":"external","external":{"channel":"dyn"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"tamper archive reader child"}]},"lifecycle":{"renew_mode":"auto"}});
        let pub_trigger=(Ring::System,model_trigger("op","operator target lifecycle"));
        let mut rig=Rig::open(&dir,&[pub_trigger.clone()],vec![tg_script(&format!("new base {child_cfg}")),tg_script("copy T2"),tg_script("copy T3"),tg_script("grant T3 T1 read")]);
        let t1=rig.host.harness().resolve("T1").unwrap(); rig.fire("op"); let t2=rig.host.harness().resolve("T2").unwrap(); for op in ["read","write","new","copy","reincarnate","pause","resume","stop","delete","renew"]{rig.host.allow_root(t1,t2,op).unwrap();}
        for _ in 0..3{rig.fire("op");} assert!(rig.refused().is_empty(),"tamper setup commands accepted: {:?}",rig.refused());
        let t3=rig.host.harness().resolve("T3").unwrap(); let h0=rig.host.archive().head(Some(t1)).unwrap(); let b0=rig.host.archive().branch_root(h0).unwrap();
        assert!(archive_reader_can_read(&rig,t3,h0),"legitimate read before checkpoint for tamper {mode}"); assert!(rig.host.checkpoint_now().is_ok());
        assert_eq!(tamper_delegated_read_fingerprint(&dir,mode),1); drop(rig);
        let mut rig2=Rig::open(&dir,&[pub_trigger.clone()],vec![tg_script("revoke T3 T1 read")]);
        let t1b=rig2.host.harness().resolve("T1").unwrap(); let t3b=rig2.host.harness().resolve("T3").unwrap();
        let conn=rig2.host.archive().open_connection().unwrap(); let t3whole:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch&&g.fields.is_none()).map(|g|(g.id,g.node)).collect(); drop(conn);
        assert!(!rig2.host.harness().has(t3b,t1b,"read"),"tamper {mode}: mismatched fingerprint must withdraw old Harness source immediately");
        assert!(t3whole.is_empty(),"tamper {mode}: old exact whole-branch row is removed after migration: {t3whole:?}");
        assert!(!archive_reader_can_read(&rig2,t3b,h0),"tamper {mode}: archive full may_read denied at restore"); assert!(!rig2.host.archive().reaches(t3b,Ring::Reactor,h0,HV::Read).unwrap());
        let p=rig2.host.archive().principal_for(t3b,Ring::Reactor).unwrap(); let conn=rig2.host.archive().open_connection().unwrap(); assert!(!conn.may_read(&p,h0).unwrap()); assert!(conn.select_as(&p,"SELECT json_extract(body,'$.content') AS content FROM items WHERE cp = ?1",&[h0.to_string().as_str()]).unwrap_or_default().is_empty(),"tamper {mode}: model/archive SQL denied after restore"); drop(conn);
        rig2.host.withdraw_root(t3b,t1b,"read"); assert!(!rig2.host.harness().has(t3b,t1b,"read")); assert!(!archive_reader_can_read(&rig2,t3b,h0),"tamper {mode}: real withdraw_root cannot revive or leave archive authority");
        let conn=rig2.host.archive().open_connection().unwrap(); let t3whole:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch&&g.fields.is_none()).map(|g|(g.id,g.node)).collect(); drop(conn); assert!(t3whole.is_empty(),"tamper {mode}: no whole branch row after withdraw_root: {t3whole:?}");
        rig2.host.resume_recovered(t1b).unwrap(); rig2.fire("op"); assert!(!rig2.host.harness().has(t3b,t1b,"read")); assert!(!archive_reader_can_read(&rig2,t3b,h0),"tamper {mode}: real scripted tg revoke path leaves archive denied");
        let conn=rig2.host.archive().open_connection().unwrap(); let t3whole:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch&&g.fields.is_none()).map(|g|(g.id,g.node)).collect(); let restricted:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch&&g.fields.is_some()).map(|g|g.id).collect(); drop(conn); assert!(t3whole.is_empty(),"tamper {mode}: no whole branch row after tg revoke: {t3whole:?}"); assert!(restricted.is_empty(),"tamper {mode}: no restricted successor was created in this fixture");
        assert!(rig2.host.checkpoint_now().is_ok()); drop(rig2);
        let rig3=Rig::open(&dir,&[],vec![]); let t1c=rig3.host.harness().resolve("T1").unwrap(); let t3c=rig3.host.harness().resolve("T3").unwrap(); assert!(!rig3.host.harness().has(t3c,t1c,"read")); assert!(!archive_reader_can_read(&rig3,t3c,h0),"tamper {mode}: cannot resurrect after restart");
        let conn=rig3.host.archive().open_connection().unwrap(); let t3whole:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch&&g.fields.is_none()).map(|g|(g.id,g.node)).collect(); drop(conn); assert!(t3whole.is_empty(),"tamper {mode}: still no whole branch row after restart: {t3whole:?}");
        assert!(rig3.host.archive().branch_root(h0).unwrap()==b0); drop(rig3); let _=std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn tampered_fingerprint_with_reused_restricted_successor_is_not_deleted_or_carried(){
    use hyperreactor_kernel::history::{Principal as HP, Scope as HS, Verb as HV};
    let dir=std::env::temp_dir().join(format!("hr-r10-tamper-reuse-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let child_cfg=json!({"source":{"kind":"external","external":{"channel":"dyn"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"tamper reuse reader child"}]},"lifecycle":{"renew_mode":"auto"}});
    let pub_trigger=(Ring::System,model_trigger("op","operator target lifecycle"));
    let mut rig=Rig::open(&dir,&[pub_trigger.clone()],vec![tg_script(&format!("new base {child_cfg}")),tg_script("copy T2"),tg_script("copy T3"),tg_script("grant T3 T1 read")]);
    let t1=rig.host.harness().resolve("T1").unwrap(); rig.fire("op"); let t2=rig.host.harness().resolve("T2").unwrap(); for op in ["read","write","new","copy","reincarnate","pause","resume","stop","delete","renew"]{rig.host.allow_root(t1,t2,op).unwrap();}
    for _ in 0..3{rig.fire("op");} assert!(rig.refused().is_empty());
    let t3=rig.host.harness().resolve("T3").unwrap(); let h0=rig.host.archive().head(Some(t1)).unwrap(); let b0=rig.host.archive().branch_root(h0).unwrap();
    assert!(rig.host.checkpoint_now().is_ok()); let old_state=std::fs::read(dir.join("state.json")).unwrap();
    let conn=rig.host.archive().open_connection().unwrap(); let old:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch&&g.fields.is_none()).collect(); assert_eq!(old.len(),1); let old_id=old[0].id; drop(conn);
    rig.host.withdraw_root(t3,t1,"read"); let new_id=rig.host.archive_mut().grant(&HP::host(),"T3",HV::Read,HS::Branch,h0,Some(&["role"])).unwrap(); assert_eq!(new_id,old_id);
    drop(rig); std::fs::write(dir.join("state.json"),&old_state).unwrap(); assert_eq!(tamper_delegated_read_fingerprint(&dir,"at"),1);
    let mut rig2=Rig::open(&dir,&[pub_trigger.clone()],vec![text_script("target commits new branch after tampered fingerprint and restricted reuse")]);
    let t1r=rig2.host.harness().resolve("T1").unwrap(); let t3r=rig2.host.harness().resolve("T3").unwrap();
    assert!(!rig2.host.harness().has(t3r,t1r,"read"),"tampered fingerprint cannot preserve old Harness source through restricted successor");
    let conn=rig2.host.archive().open_connection().unwrap(); let rows:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch).map(|g|(g.id,g.node,g.fields)).collect(); drop(conn);
    assert_eq!(rows,vec![(new_id,b0,Some(FieldAccess::from_legacy(vec!["role".to_string()])))],"tampered ledger mismatch does not delete or adopt restricted successor: {rows:?}");
    assert!(!archive_reader_can_read(&rig2,t3r,h0),"tampered old whole-branch authority denied");
    let p=rig2.host.archive().principal_for(t3r,Ring::Reactor).unwrap(); let conn=rig2.host.archive().open_connection().unwrap(); assert!(!conn.may_read(&p,h0).unwrap()); assert!(conn.authorized(&p,HV::Read).unwrap().contains(&h0),"restricted projection remains independently valid"); drop(conn);
    rig2.host.withdraw_root(t3r,t1r,"read"); let conn=rig2.host.archive().open_connection().unwrap(); let rows:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch).map(|g|(g.id,g.fields)).collect(); drop(conn); assert_eq!(rows,vec![(new_id,Some(FieldAccess::from_legacy(vec!["role".to_string()])))],"real withdraw leaves restricted successor untouched");
    rig2.host.resume_recovered(t1r).unwrap();
    rig2.fire_new_branch(t1r);
    let h1 = rig2.host.archive().head(Some(t1r)).unwrap();
    let b1 = rig2.host.archive().branch_root(h1).unwrap();
    assert_ne!(b1, b0);
    let conn=rig2.host.archive().open_connection().unwrap(); let rows:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch).map(|g|(g.id,g.node,g.fields)).collect(); drop(conn); assert_eq!(rows,vec![(new_id,b0,Some(FieldAccess::from_legacy(vec!["role".to_string()])))],"no whole carry/widening from tampered legacy id after new branch"); assert!(!archive_reader_can_read(&rig2,t3r,h1));
    assert!(rig2.host.checkpoint_now().is_ok()); drop(rig2);
    let rig3=Rig::open(&dir,&[],vec![]); let t1s=rig3.host.harness().resolve("T1").unwrap(); let t3s=rig3.host.harness().resolve("T3").unwrap(); assert!(!rig3.host.harness().has(t3s,t1s,"read")); assert!(!archive_reader_can_read(&rig3,t3s,h1));
    let conn=rig3.host.archive().open_connection().unwrap(); let rows:Vec<_>=conn.all_live_grants().unwrap().into_iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch).map(|g|(g.id,g.node,g.fields)).collect(); drop(conn); assert_eq!(rows,vec![(new_id,b0,Some(FieldAccess::from_legacy(vec!["role".to_string()])))]);
    drop(rig3); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn tampered_branch_with_live_unrestricted_whole_row_is_refused_fail_closed(){
    let dir=std::env::temp_dir().join(format!("hr-r10-tamper-branch-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let child_cfg=json!({"source":{"kind":"external","external":{"channel":"dyn"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"tamper branch reader child"}]},"lifecycle":{"renew_mode":"auto"}});
    let pub_trigger=(Ring::System,model_trigger("op","operator target lifecycle"));
    let mut rig=Rig::open(&dir,&[pub_trigger.clone()],vec![tg_script(&format!("new base {child_cfg}")),tg_script("copy T2"),tg_script("copy T3"),tg_script("grant T3 T1 read")]);
    let t1=rig.host.harness().resolve("T1").unwrap(); rig.fire("op"); let t2=rig.host.harness().resolve("T2").unwrap(); for op in ["read","write","new","copy","reincarnate","pause","resume","stop","delete","renew"]{rig.host.allow_root(t1,t2,op).unwrap();}
    for _ in 0..3{rig.fire("op");} assert!(rig.refused().is_empty()); assert!(rig.host.checkpoint_now().is_ok()); drop(rig);
    let path=dir.join("state.json"); let raw=std::fs::read_to_string(&path).unwrap(); let mut env:hyperreactor_kernel::checkpoint::CheckpointEnvelope=serde_json::from_str(&raw).unwrap();
    let mut changed=0; for entry in &mut env.payload.host.archive_acl { if entry.kind=="read" && entry.verb=="read" && entry.holder=="T3" { let branch=entry.branch.expect("delegated branch recorded"); entry.branch=Some(branch+777); changed+=1; } } assert_eq!(changed,1);
    env.checksum=hyperreactor_kernel::checkpoint::payload_checksum(&env.payload).unwrap(); std::fs::write(&path,serde_json::to_string(&env).unwrap()).unwrap();
    let err=match Rig::try_open(&dir,&[pub_trigger],vec![]){Ok(_)=>panic!("tampered branch with live unrestricted whole row must refuse restore"),Err(error)=>error};
    assert!(err.contains("mismatched fingerprint or branch")&&err.contains("ambiguous unrestricted whole-branch row")&&err.contains("refusing unsafe restore"),"explicit fail-closed branch tamper error: {err}");
    let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn round143_v2_pending_checkpoint_recovery_end_to_end_host_restores_safely_failclosed() {
    use hyperreactor_kernel::checkpoint::{CheckpointEnvelope, PendingItem};
    use hyperreactor_kernel::history::{Principal as HP, Scope as HS, Verb as HV};
    let dir=std::env::temp_dir().join(format!("hr-r143-v2-pending-recovery-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let child_cfg=json!({"source":{"kind":"external","external":{"channel":"dyn"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"archive reader child"}]},"lifecycle":{"renew_mode":"auto"}});
    let pub_trigger=(Ring::System,model_trigger("op","operator target lifecycle"));
    let mut rig=Rig::open(&dir,&[pub_trigger.clone()],vec![tg_script(&format!("new base {child_cfg}")),tg_script("copy T2"),tg_script("copy T3"),tg_script("grant T3 T1 read")]);
    let t1=rig.host.harness().resolve("T1").unwrap(); rig.fire("op");
    let t2=rig.host.harness().resolve("T2").unwrap(); for op in ["read","write","new","copy","reincarnate","pause","resume","stop","delete","renew"]{rig.host.allow_root(t1,t2,op).unwrap();}
    for _ in 0..3{rig.fire("op");} assert!(rig.refused().is_empty(),"setup commands accepted: {:?}",rig.refused());
    let t3=rig.host.harness().resolve("T3").unwrap(); let h0=rig.host.archive().head(Some(t1)).unwrap(); let b0=rig.host.archive().branch_root(h0).unwrap();
    assert!(archive_reader_can_read(&rig,t3,h0),"T3 initially has full delegated read on old branch");
    // Independent host-created v2 restricted grant, not in Host archive_acl ledger; restart must leave it restricted and live.
    let viewer_id=rig.host.archive_mut().grant_paths(&HP::host(),"phase143-viewer",HV::Read,HS::Branch,b0,&["role"]).unwrap(); assert!(viewer_id>0);
    assert!(rig.host.checkpoint_now().is_ok());
    let conn=rig.host.archive().open_connection().unwrap(); let gs=conn.all_live_grants().unwrap(); let old:Vec<_>=gs.iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch&&g.fields.is_none()).collect();
    assert_eq!(old.len(),1,"one T3 whole branch grant before checkpoint"); let old_id=old[0].id; let old_branch=old[0].node; assert_eq!(old_branch,b0); drop(conn);
    let v2=r#"{"format":"hyperreactor.field-paths/2","paths":[["role"]]}"#;
    { let db_path=dir.join("archive.sqlite"); let conn=rusqlite::Connection::open(&db_path).unwrap(); conn.execute("UPDATE grants SET fields=?1 WHERE id=?2",rusqlite::params![v2,old_id]).unwrap(); }
    let raw=std::fs::read_to_string(dir.join("state.json")).unwrap(); let mut env:CheckpointEnvelope=serde_json::from_str(&raw).unwrap();
    let access:FieldAccess=serde_json::from_str(v2).unwrap(); let mut updated=0;
    for entry in &mut env.payload.host.archive_acl { if entry.kind=="read" && entry.holder=="T3" && entry.grant_id==old_id { assert_eq!(entry.verb,"read"); let fp=entry.fingerprint.as_mut().expect("v2 fingerprint slot"); assert!(fp.fields.is_none(),"pre-injection full fingerprint"); fp.fields=Some(access.clone()); updated+=1; } }
    assert_eq!(updated,1,"exactly one Host-managed T3 archive ACL fingerprint carries the v2 access restriction");
    env.payload.pending.model_rounds.push(PendingItem{kind:"model_round".into(),id:"round:143".into(),round:Some(143),trigger:None,..Default::default()});
    env.payload.pending.device_effects.push(PendingItem{kind:"device_effect".into(),id:"pending:143".into(),round:None,trigger:None,..Default::default()});
    env.checksum=hyperreactor_kernel::checkpoint::payload_checksum(&env.payload).unwrap();
    drop(rig); std::fs::write(dir.join("state.json"),serde_json::to_string(&env).unwrap()).unwrap();
    // ACTUAL Host::try_new recovery from sealed durable state.json with pending descriptors and typed v2 fingerprint; not a serde-only test.
    let rig2 = Rig::open(&dir, &[pub_trigger.clone()], vec![]);
    let report=rig2.host.recovery_report().expect("Host recovery report present"); assert!(report.interrupted.iter().any(|i|i.id=="round:143"),"pending model descriptor reported as interrupted: {:?}",report.interrupted); assert!(report.uncertain.iter().any(|i|i.id=="pending:143"),"pending device descriptor reported uncertain: {:?}",report.uncertain);
    let t1b=rig2.host.harness().resolve("T1").unwrap(); let t3b=rig2.host.harness().resolve("T3").unwrap();
    assert!(!rig2.host.harness().has(t3b,t1b,"read"),"v2 restricted archive grant must NEVER preserve a full Harness read source");
    let conn=rig2.host.archive().open_connection().unwrap(); let live=conn.all_live_grants().unwrap();
    let viewer=live.iter().find(|g|g.holder=="phase143-viewer").expect("unmanaged v2 grant survives actual Host recovery"); assert_eq!(viewer.id,viewer_id); assert!(viewer.fields.as_ref().unwrap().is_nested());
    let outside=HP::new("phase143-viewer",Ring::Reactor,2).unwrap(); let rows=conn.select_as(&outside,"SELECT body FROM items ORDER BY cp,pos",&[]).unwrap(); assert!(!rows.is_empty(),"restricted viewer still reaches permitted rows after Host recovery"); for row in &rows { let b:Value=serde_json::from_str(row[0].as_str().unwrap()).unwrap(); assert!(b.get("role").is_some() && b.get("content").is_none(),"restored unrelated v2 grant stays restricted: {b}"); }
    assert!(!archive_reader_can_read(&rig2,t3b,h0),"Host must not treat typed restricted v2 grant as full read");
    let t3_rows:Vec<_>=live.iter().filter(|g|g.holder=="T3"&&g.verb==HV::Read&&g.scope==HS::Branch).collect(); for g in &t3_rows { assert!(g.fields.is_some(),"no T3 full read may be recreated by recovery: {g:?}"); }
    assert!(t3_rows.is_empty(),"recovery withdrew the v2-restricted T3 managed read and revoked/cleaned its branch row, never restoring full: {t3_rows:?}");
    assert!(!rig2.host.archive().reaches(t3b,Ring::Reactor,h0,HV::Read).unwrap(),"v2-restricted managed read gone after recovery cleanup");
    assert_eq!(viewer.id,viewer_id); assert_eq!(viewer.node,b0);
    drop(conn); drop(rig2); let _=std::fs::remove_dir_all(&dir);
}
