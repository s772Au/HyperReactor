//! P08 r2: real scripted-model dynamic tg new -> durable checkpoint -> new Host ->
//! paused restore -> explicit resume -> new LLM round from restored prefix.
use hyperreactor_kernel::{
    contract::Status,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput},
    },
    security::{Mode, Policy, Rule},
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

const NOW: u64 = 1_000_000; const LATE: u64 = 99_000_000_000_000;
fn open_policy() -> Policy { let mut p=Policy::default(); for r in [Rule::TargetIdentity,Rule::HitTestMissing,Rule::HitTestFailed,Rule::UnidentifiedTarget] { p.set(r,Mode::Off); } p }
fn step_done() -> Step { Step::Event(TransportEvent::Completed { usage: None }) }
fn tg(cmd: &str) -> Step { Step::Event(TransportEvent::FunctionArgsDone { call_id: "c0".into(), name: "tg".into(), arguments: json!({"cmd":cmd}).to_string() }) }
fn text(t: &str) -> Step { Step::Event(TransportEvent::TextDelta(t.into())) }
fn config_text(dir: &std::path::Path) -> String {
    let arch=dir.join("archive.sqlite").to_string_lossy().replace('\\',"/"); let cp=dir.join("state.json").to_string_lossy().replace('\\',"/");
    json!({"device":{"url":"page.html"},"kernel":{"slots":12},"tools":{"enabled":false},"panel":{"port":0},
        "model":{"kind":"script","path":"unused.json"},"archive":{"mode":"durable","path":arch},"checkpoint":{"mode":"durable","path":cp,"fsync":"FULL"},"recovery":{"on_restart":"pause"},
        "triggers":[{"slot":0,"ring":"system","owner":"host","rights":["fire","renew","commit","inference","hid","tts","view","signal"],
          "root_grants":[{"holder":"self","target":"self","right":"read"},{"holder":"self","target":"self","right":"new"},{"holder":"self","target":"self","right":"renew"},{"holder":"self","target":"self","right":"copy"},{"holder":"self","target":"self","right":"reincarnate"}],
          "source":{"kind":"external","external":{"channel":"op"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},
          "input":{"blocks":[{"kind":"text","text":"operator"}]},"lifecycle":{"renew_mode":"auto"}}]
    }).to_string()
}
struct Rig { host: Host, transport: ScriptedTransport, now: u64 }
impl Rig {
    fn start(dir: &std::path::Path, scripts: Vec<Vec<Step>>) -> Self {
        let text=config_text(dir); let (mut config, resolved)=HostConfig::check(&text,NOW).expect("config"); config.security.policy=open_policy();
        let transport=ScriptedTransport::new(scripts); let mut deps=HostDeps::new(Arc::new(RecordingDevice::default())); deps.model=Some(Arc::new(transport.clone())); deps.output=Arc::new(RecordingOutput::new()); deps.clock=Arc::new(ManualClock::new(NOW));
        let mut host=Host::try_new(config,deps).expect("host start");
        if host.recovery_report().is_none() {
            for trigger in &resolved.triggers { host.register_planned(trigger,NOW).unwrap(); }
            for trigger in &resolved.triggers { for grant in &trigger.grants { let holder=host.harness().resolve(&grant.holder).unwrap(); let target=host.harness().resolve(&grant.target).unwrap(); host.allow_root(holder,target,&grant.op).unwrap(); } }
        }
        let mut rig=Self { host, transport, now: NOW }; rig.observe(); rig
    }
    fn step(&mut self) { self.host.step(self.now); self.now += 1_000; }
    fn until(&mut self, done: impl Fn(&Self)->bool) -> bool { for _ in 0..4000 { self.step(); if done(self) { return true; } std::thread::sleep(Duration::from_micros(200)); } false }
    fn observe(&mut self) { assert!(self.until(|r| r.host.scene().observed), "scene observed"); }
    fn settle(&mut self) { assert!(self.until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()), "host idle"); }
    fn deliver(&mut self, channel: &str) { let n=self.host.deliver(Event::ExternalChannel { channel: channel.into() }, self.now); assert_eq!(n,1,"one turn on {channel}"); self.now+=1_000; self.settle(); }
}

#[test]
fn scripted_model_tg_new_checkpoint_restore_pause_resume_and_new_llm_round() {
    let dir=std::env::temp_dir().join(format!("hr-recovery-scripted-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let child_cfg=json!({"source":{"kind":"external","external":{"channel":"dyn"}},"limits":{"max_fires":3,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"recovered child"}]},"lifecycle":{"renew_mode":"auto"}});
    let cmd=format!("new base {}",child_cfg);
    let mut rig=Rig::start(&dir, vec![vec![tg(&cmd), step_done()]]);
    rig.deliver("op");
    assert!(rig.host.bus().snapshot(0).iter().all(|e| e.kind != hyperreactor_kernel::obs::EventKind::Other("intent.refused".into())), "tg new not refused: {:?}", rig.host.bus().snapshot(0).iter().filter(|e| e.kind==hyperreactor_kernel::obs::EventKind::Other("intent.refused".into())).map(|e|e.data.clone()).collect::<Vec<_>>());
    let t2=rig.host.harness().resolve("T2").expect("scripted tg new created dynamic T2");
    let cfg=rig.host.kernel().config(t2).unwrap().clone(); assert_eq!(cfg.identity.owner,"T1"); assert_eq!(cfg.limits.max_fires,Some(3));
    assert_eq!(rig.host.kernel().state(t2).unwrap().status(),Status::Running);
    let h1=rig.host.archive().head(Some(t2));
    let rev=rig.host.checkpoint_now().expect("durable commit after tg new"); assert!(rev>=1);
    let t2info=rig.host.kernel().state(t2).unwrap().parts().clone(); let key=(t2.slot(),t2info.generation); let _=key;
    let transport_before=rig.transport.requests().len(); drop(rig);
    // New process-equivalent Host from the same durable files; only the model transport is fresh scripted text.
    let mut rig2=Rig::start(&dir, vec![vec![text("recovered new round"), step_done()]]);
    let report=rig2.host.recovery_report().expect("recovered report").clone(); assert!(report.paused_triggers.iter().any(|p| p.slot==t2.slot()&&p.generation==t2info.generation));
    let t2b=rig2.host.harness().resolve("T2").expect("stable T2 id after restart"); assert_eq!(t2b.slot(),t2.slot()); assert_eq!(rig2.host.kernel().config(t2b).unwrap().identity.owner,"T1");
    assert_eq!(rig2.host.kernel().state(t2b).unwrap().status(),Status::Paused);
    assert_eq!(rig2.transport.requests().len(),0,"paused recovered Trigger issues no model request");
    rig2.host.deliver(Event::ExternalChannel { channel:"dyn".into() }, rig2.now); rig2.now+=1_000; rig2.settle();
    assert_eq!(rig2.transport.requests().len(),0,"delivery while paused does not reach model");
    rig2.host.resume_recovered(t2b).expect("explicit resume");
    rig2.host.deliver(Event::ExternalChannel { channel:"dyn".into() }, rig2.now); rig2.now+=1_000; rig2.settle();
    assert!(rig2.transport.requests().len()>=1,"resumed recovered LLM Trigger issues a new scripted model request");
    assert!(rig2.host.kernel().state(t2b).unwrap().fires()>=1,"resumed round uses restored receipt/run counter");
    assert!(rig2.host.archive().await_writes(Duration::from_secs(2)), "archive writer flushes the resumed round before its head is visible");
    let h2=rig2.host.archive().head(Some(t2b)); assert!(h2.is_some(),"new LLM round commits on restored archive prefix");
    if let (Some(a),Some(b))=(h1,h2) { assert_ne!(a,b,"new round creates a new committed archive node, no ghost replay"); }
    assert!(rig2.transport.requests().len()>0 && transport_before==1,"old Host only issued operator command request");
    drop(rig2); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn scripted_tg_lifecycle_copy_set_pause_resume_extend_reincarnate_survives_restart() {
    let dir=std::env::temp_dir().join(format!("hr-recovery-matrix-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let child_cfg=json!({"source":{"kind":"external","external":{"channel":"dyn"}},"limits":{"max_fires":3,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"matrix child"}]},"lifecycle":{"renew_mode":"auto"}});
    let cmds=vec![
        format!("new base {}",child_cfg),
        "copy T2".to_owned(),
        "set T2 {\"limits\":{\"max_fires\":7}}".to_owned(),
        "pause T2".to_owned(),
        "resume T2".to_owned(),
        "extend T2 {\"limits\":{\"max_fires\":9}}".to_owned(),
        "reincarnate T2 {\"limits\":{\"max_fires\":11}}".to_owned(),
        "reincarnate T2.2 {\"limits\":{\"max_fires\":12}}".to_owned(),
    ];
    let mut scripts: Vec<Vec<Step>>=Vec::new();
    for cmd in &cmds { scripts.push(vec![tg(cmd),step_done()]); }
    // A real model completion on the first dynamic child before lifecycle edits.
    let mut rig=Rig::start(&dir, { let mut s=Vec::new(); s.push(vec![tg(&cmds[0]),step_done()]); s.push(vec![text("dyn one"),step_done()]); for c in &cmds[1..] { s.push(vec![tg(c),step_done()]); } s });
    let t1=rig.host.harness().resolve("T1").unwrap();
    rig.deliver("op");
    let t2=rig.host.harness().resolve("T2").expect("new base created T2");
    for op in ["read","write","copy","pause","resume","reincarnate","renew","stop","delete","new"] { rig.host.allow_root(t1,t2,op).unwrap(); }
    rig.deliver("dyn"); assert!(rig.host.kernel().state(t2).unwrap().fires()>=1,"T2 ran one scripted model round");
    let _t2used = rig.host.kernel().state(t2).unwrap().fires();
    let scripts_left=cmds.len()-1; let _=scripts_left;
    for (idx,cmd) in cmds.iter().enumerate().skip(1) {
        rig.deliver("op");
        let refused: Vec<_>=rig.host.bus().snapshot(0).into_iter().filter(|e| e.kind==hyperreactor_kernel::obs::EventKind::Other("intent.refused".into())).collect();
        assert!(refused.is_empty(),"command {idx} `{cmd}` refused: {:?}", refused.iter().map(|e|e.data.clone()).collect::<Vec<_>>());
        if idx==1 { assert!(rig.host.harness().resolve("T3").is_ok(),"copy T2 created T3"); }
        if idx==2 { assert_eq!(rig.host.kernel().config(t2).unwrap().limits.max_fires,Some(7)); }
        if idx==3 { assert_eq!(rig.host.kernel().state(t2).unwrap().status(),Status::Paused); }
        if idx==4 { assert_eq!(rig.host.kernel().state(t2).unwrap().status(),Status::Running); }
        if idx==5 { assert_eq!(rig.host.kernel().config(t2).unwrap().limits.max_fires,Some(9)); }
        if idx==6 { let fresh=rig.host.harness().resolve("T2.2").expect("first reincarnation"); assert_eq!(rig.host.kernel().config(fresh).unwrap().limits.max_fires,Some(11)); assert_ne!(fresh,t2); }
        if idx==7 { let fresh=rig.host.harness().resolve("T2.3").expect("second reincarnation"); assert_eq!(rig.host.kernel().config(fresh).unwrap().limits.max_fires,Some(12)); assert!(rig.host.kernel().state(t2).is_none()||rig.host.kernel().state(t2).is_some_and(|s|s.status()!=Status::Running)); }
    }
    let final_t2=rig.host.harness().resolve("T2.3").expect("final generation");
    let t3=rig.host.harness().resolve("T3").unwrap();
    let old_handle = t2;
    let rev=rig.host.checkpoint_now().unwrap(); assert!(rev>=1);
    let before_t3=rig.host.kernel().config(t3).unwrap().clone(); let before_final=rig.host.kernel().config(final_t2).unwrap().clone();
    drop(rig);
    let mut rig2=Rig::start(&dir, vec![vec![text("final new round"),step_done()]]);
    let report=rig2.host.recovery_report().unwrap().clone(); assert!(report.paused_triggers.len()>=3,"T3 + T2.3 + T1 paused: {}",report.paused_triggers.len());
    let t3b=rig2.host.harness().resolve("T3").expect("T3 stable after restart"); let finalb=rig2.host.harness().resolve("T2.3").expect("T2.3 stable after restart");
    assert_eq!(t3b.slot(),t3.slot()); assert_eq!(finalb.slot(),final_t2.slot());
    assert_eq!(*rig2.host.kernel().config(t3b).unwrap(),before_t3); assert_eq!(*rig2.host.kernel().config(finalb).unwrap(),before_final);
    assert_eq!(rig2.host.kernel().config(finalb).unwrap().limits.max_fires,Some(12));
    assert_eq!(rig2.host.kernel().config(t3b).unwrap().identity.owner,"T1");
    assert_eq!(rig2.host.kernel().state(finalb).unwrap().status(),Status::Paused); assert_eq!(rig2.host.kernel().state(t3b).unwrap().status(),Status::Paused);
    assert!(rig2.host.kernel().state(old_handle).is_none()||rig2.host.kernel().state(old_handle).is_some_and(|s|s.status()!=Status::Running),"old T2 generation never revived");
    assert_eq!(rig2.transport.requests().len(),0,"paused matrix triggers issue no request");
    rig2.host.resume_recovered(finalb).unwrap(); rig2.host.deliver(Event::ExternalChannel{channel:"dyn".into()},rig2.now); rig2.now+=1_000; rig2.settle();
    assert!(rig2.transport.requests().len()>=1,"resumed final generation issues a new scripted LLM request");
    assert!(rig2.host.kernel().state(finalb).unwrap().fires()>=1,"new generation starts fresh round after resume");
    drop(rig2); let _=std::fs::remove_dir_all(&dir);
}
