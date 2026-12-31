//! P08 real-subprocess durability test. A child Host writes a durable checkpoint
//! and is TerminateProcess-killed; the parent reclaims the stale lock and opens
//! the paused recovered Host from the same files.
use hyperreactor_kernel::{
    security::{Mode, Policy as SecurityPolicy, Rule}, tools::Action, transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent, testing::{ScriptedTransport, Step}},
    contract::perm::Level, macros::{MacroDef, Principal},
    Rights, Ring,
    contract::{TriggerConfig, config::{ExternalSpec, ProgramRef, RenewMode, SourceKind, TargetKind, Protocol, BlockKind, BlockSpec}},
    entries::Access,
    host::{Host, HostDeps, ManualClock, config::{HostConfig, ArchiveMode, CheckpointMode}, program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec}, testing::{RecordingDevice, RecordingOutput, scene}},
    programs::{Limits, Policy},
    triggers::Event,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const NOW: u64 = 7_000_000;
fn config(dir: &Path) -> HostConfig {
    let mut c = HostConfig::default(); c.tools.enabled = false; c.concurrency.slots = 8;
    c.security.policy = open_policy();
    c.archive.path = Some(dir.join("archive.sqlite").to_string_lossy().into_owned()); c.archive.mode = Some(ArchiveMode::Durable);
    c.checkpoint.mode = CheckpointMode::Durable; c.checkpoint.path = Some(dir.join("state.json").to_string_lossy().into_owned());
    c
}
fn registry() -> ProgramRegistry {
    let body = Arc::new(|ctx: &mut ProgramCtx| { ctx.reply(json!({"ok": true})); Ok(()) });
    let limits = Limits { concurrency: 2.try_into().unwrap(), pending_per_trigger: 4.try_into().unwrap(), default: Policy::Ordered, rights: Rights::ALL };
    let mut r = ProgramRegistry::new();
    r.install(ProgramSpec::new(88, limits).entry(EntrySpec { name: "run".into(), access: Access::Concurrent(1.try_into().unwrap()), default: Policy::Ordered, rights: Rights::ALL, body: Body::Thread(body) }));
    r
}
fn trigger() -> TriggerConfig {
    let mut c = TriggerConfig::default(); c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec { channel: "go".into() });
    c.target.kind = TargetKind::Program; c.target.program = Some(ProgramRef { id: 88, version: None, function: "run".into() });
    c.limits.max_fires = Some(4); c.limits.expires_at_us = Some(NOW + 500_000_000); c.lifecycle.renew_mode = RenewMode::Auto; c
}
fn open(dir: &Path) -> Host {
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/process", 1, 1)));
    let mut deps = HostDeps::new(device); deps.output = Arc::new(RecordingOutput::new()); deps.programs = registry(); deps.clock = Arc::new(ManualClock::new(NOW));
    Host::try_new(config(dir), deps).expect("open durable Host")
}

#[test]
fn recovery_worker() {
    let Ok(dir) = std::env::var("HR_RECOVERY_CHILD_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let mut host = open(&dir);
    let _h = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger()), NOW).unwrap();
    host.checkpoint_now().expect("child checkpoint_now");
    std::fs::write(dir.join("ready"), "ready").unwrap();
    // Stay alive (holding the lock) until the parent hard-kills this process.
    loop { std::thread::sleep(Duration::from_millis(50)); }
}

#[test]
fn real_child_kill_reclaims_stale_lock_and_restarts_paused_from_last_complete_revision() {
    let dir = std::env::temp_dir().join(format!("hr-recovery-process-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut child = std::process::Command::new(exe)
        .arg("--exact").arg("recovery_worker").arg("--nocapture")
        .env("HR_RECOVERY_CHILD_DIR", &dir)
        .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
        .spawn().expect("spawn recovery child");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !dir.join("ready").exists() {
        if Instant::now() > deadline { let _ = child.kill(); panic!("child did not write its durable checkpoint"); }
        if let Ok(Some(status)) = child.try_wait() { panic!("child exited before ready: {status}"); }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Hard kill: no Drop, no lock cleanup, no final flush.
    child.kill().expect("terminate child"); let _ = child.wait();
    let lock = dir.join("state.json.lock");
    assert!(lock.exists(), "a hard-killed process leaves its owner marker behind");
    let host = open(&dir);
    let report = host.recovery_report().expect("parent recovered child checkpoint");
    assert!(report.recovered && report.revision >= 1);
    assert_eq!(report.paused_triggers.len(), 1);
    let t1 = host.harness().resolve("T1").expect("stable recovered label");
    let mut host = host;
    assert_eq!(host.kernel().state(t1).unwrap().status(), hyperreactor_kernel::contract::Status::Paused);
    host.resume_recovered(t1).expect("explicit resume after hard kill");
    assert_eq!(host.kernel().state(t1).unwrap().status(), hyperreactor_kernel::contract::Status::Running);
    host.deliver(Event::ExternalChannel { channel: "go".into() }, NOW + 100);
    host.step(NOW + 110);
    drop(host);
    assert!(!lock.exists(), "clean owner removes its lock; stale lock was reclaimed");
    let _ = std::fs::remove_dir_all(&dir);
}

fn open_policy() -> SecurityPolicy { let mut p=SecurityPolicy::default(); for r in [Rule::TargetIdentity,Rule::HitTestMissing,Rule::HitTestFailed,Rule::UnidentifiedTarget] { p.set(r,Mode::Off); } p }
fn effect_trigger() -> TriggerConfig {
    let mut c=TriggerConfig::default(); c.source.kind=SourceKind::External; c.source.external=Some(ExternalSpec{channel:"effect".into()});
    c.target.kind=TargetKind::Program; c.target.program=Some(ProgramRef{id:89,version:None,function:"run".into()});
    c.limits.max_fires=Some(4); c.limits.expires_at_us=Some(NOW+500_000_000); c.lifecycle.renew_mode=RenewMode::Auto; c
}
fn effect_registry(ready_marker: PathBuf) -> ProgramRegistry {
    let body=Arc::new(move |ctx: &mut ProgramCtx| { let _=std::fs::write(&ready_marker,"sent"); let _=ctx.act(Action::Display { text: "in-flight effect".into() }); std::thread::sleep(Duration::from_secs(30)); Ok(()) });
    let limits=Limits{concurrency:2.try_into().unwrap(),pending_per_trigger:4.try_into().unwrap(),default:Policy::Ordered,rights:Rights::ALL};
    let mut r=ProgramRegistry::new(); r.install(ProgramSpec::new(89,limits).entry(EntrySpec{name:"run".into(),access:Access::Concurrent(1.try_into().unwrap()),default:Policy::Ordered,rights:Rights::ALL,body:Body::Thread(body)})); r
}

/// A transport that proves it was reached during `Host::step` and then hard-
/// aborts the child process from inside the external dispatch call. No final step
/// checkpoint is ever written; only the granular write-ahead descriptor survives.
struct AbortInStream { marker: PathBuf }
impl ModelTransport for AbortInStream {
    fn stream_into(&self, _req: ModelRequest, _cancel: CancelToken, _sink: EventSink) {
        let _ = std::fs::write(&self.marker, "inside_stream");
        std::process::abort();
    }
}

fn macro_model_def() -> serde_json::Value {
    json!({ "id": "waitmac", "version": 1, "name": "waiting model macro", "description": "blocks in an unfinished macro model stream",
        "owner": "T1", "ring": "supervisor", "params": [], "returns": "text",
        "steps": [
            {"id": "ask", "rights": ["inference"], "output": {"name": "answer", "ty": "text"}, "body": {"kind": "model", "prompt": "wait for model", "effort": "low", "tools": [], "inputs": []}},
            {"id": "return", "after": ["ask"], "rights": [], "body": {"kind": "return", "value": {"$step": "ask"}}}
        ],
        "effects": {"actions": [], "resources": [], "max_effects": 0, "allow_high_risk": false},
        "data_scope": {"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false},
        "budget": {"max_model_rounds": 1, "max_program_calls": 0, "max_effects": 0, "max_wall_ms": 600000, "max_steps": 4},
        "lifetime": {"ttl_ms": 600000, "max_invocations": 100},
        "required_rights": ["inference"]
    })
}

fn llm_flow_trigger(tools_tail: &[&str], text: &str) -> TriggerConfig {
    let mut c=TriggerConfig::default(); c.source.kind=SourceKind::External; c.source.external=Some(ExternalSpec{channel:"flow".into()}); c.target.kind=TargetKind::Llm; c.inference.protocol=Protocol::Functions; c.input.blocks=vec![BlockSpec{kind:BlockKind::Text,text:text.into(),..Default::default()}]; c.input.tools.tail=tools_tail.iter().map(|s| s.to_string()).collect(); c.limits.max_fires=Some(8); c.limits.expires_at_us=Some(NOW+500_000_000); c.lifecycle.renew_mode=RenewMode::Auto; c
}
fn open_point(dir: &Path, point: &str, programs: ProgramRegistry, model: Option<Arc<dyn ModelTransport + Send + Sync>>, device: Arc<dyn hyperreactor_kernel::adapter::Device>) -> Host {
    let _ = point;
    let mut deps=HostDeps::new(device); deps.output=Arc::new(RecordingOutput::new()); deps.programs=programs; deps.clock=Arc::new(ManualClock::new(NOW)); deps.model=model; Host::try_new(config(dir),deps).expect("open point Host")
}

#[test]
fn recovery_point_worker() {
    let Ok(dir)=std::env::var("HR_RECOVERY_POINT_DIR") else { return; };
    let Ok(point)=std::env::var("HR_RECOVERY_POINT_KIND") else { return; };
    let dir=PathBuf::from(dir);
    match point.as_str() {
        "model" => {
            let transport=ScriptedTransport::repeating(vec![Step::Block]);
            let mut host=open_point(&dir,"model",registry(),Some(Arc::new(transport)),Arc::new(RecordingDevice::new(scene("https://example.com/point",1,1))));
            let mut c=TriggerConfig::default(); c.source.kind=SourceKind::External; c.source.external=Some(ExternalSpec{channel:"flow".into()}); c.target.kind=TargetKind::Llm; c.inference.protocol=Protocol::Functions; c.input.blocks=vec![BlockSpec{kind:BlockKind::Text,text:"wait for model stream".into(),..Default::default()}]; c.limits.max_fires=Some(5); c.limits.expires_at_us=Some(NOW+500_000_000); c.lifecycle.renew_mode=RenewMode::Explicit;
            host.register(0,Ring::Reactor,Rights::ALL,Arc::new(c),NOW).unwrap();
            for i in 0..500 { host.step(NOW+1+i*10); if host.scene().observed { break; } std::thread::sleep(Duration::from_millis(1)); }
            assert!(host.scene().observed,"model worker observed scene");
            let started=host.deliver(Event::ExternalChannel{channel:"flow".into()},NOW+50_000); assert_eq!(started,1,"model worker delivered flow");
            for i in 0..500 { host.step(NOW+10+i*1000); if host.bus().snapshot(0).iter().any(|e| e.kind == hyperreactor_kernel::obs::EventKind::RoundAssembled) { break; } std::thread::sleep(Duration::from_millis(1)); }
            assert!(host.bus().snapshot(0).iter().any(|e| e.kind == hyperreactor_kernel::obs::EventKind::RoundAssembled),"model stream waiting");
            std::fs::write(dir.join("settled"),"settled").unwrap();
            loop { std::thread::sleep(Duration::from_millis(50)); }
        }
        "program" => {
            let marker=dir.join("worker_entered");
            let reg=effect_registry(marker.clone());
            let mut host=open_point(&dir,"program",reg,None,Arc::new(RecordingDevice::default()));
            host.register(0,Ring::Reactor,Rights::ALL,Arc::new(effect_trigger()),NOW).unwrap();
            host.deliver(Event::ExternalChannel{channel:"effect".into()},NOW+1);
            for i in 0..800 { host.step(NOW+10+i*1000); if marker.exists() && !host.rounds().is_empty() { break; } std::thread::sleep(Duration::from_millis(1)); }
            assert!(marker.exists(),"program worker entered body");
            assert!(!host.rounds().is_empty(),"program round still in flight");
            std::fs::write(dir.join("settled"),"settled").unwrap();
            loop { std::thread::sleep(Duration::from_millis(50)); }
        }
        "device" => {
            let device=Arc::new(RecordingDevice::new(scene("https://example.com/point",1,1))); device.hold_acts(true);
            let transport=ScriptedTransport::new(vec![vec![Step::Event(TransportEvent::FunctionArgsDone{call_id:"c1".into(),name:"click".into(),arguments:"{\"x\":1,\"y\":2}".into()}),Step::Event(TransportEvent::Completed{usage:None})]]);
            let mut c=TriggerConfig::default(); c.source.kind=SourceKind::External; c.source.external=Some(ExternalSpec{channel:"flow".into()}); c.target.kind=TargetKind::Llm; c.inference.protocol=Protocol::Functions; c.input.blocks=vec![BlockSpec{kind:BlockKind::Text,text:"dispatch device effect".into(),..Default::default()}]; c.input.tools.tail=vec!["click".into()]; c.limits.max_fires=Some(5); c.limits.expires_at_us=Some(NOW+500_000_000); c.lifecycle.renew_mode=RenewMode::Explicit;
            let mut host=open_point(&dir,"device",registry(),Some(Arc::new(transport)),device);
            let h=host.register(0,Ring::Reactor,Rights::ALL,Arc::new(c),NOW).unwrap();
            for i in 0..500 { host.step(NOW+1+i*10); if host.scene().observed { break; } std::thread::sleep(Duration::from_millis(1)); } assert!(host.scene().observed);
            host.deliver(Event::ExternalChannel{channel:"flow".into()},NOW+50_000);
            for i in 0..300 { host.step(NOW+60_000+i*1000); if host.pending_device_effects()>0 { break; } std::thread::sleep(Duration::from_millis(1)); }
            let dbg=format!("pending={} rounds={} llm={} events={:?} status={:?}",host.pending_device_effects(),host.rounds().len(),host.llm_rounds().len(),host.bus().snapshot(0).iter().map(|e|e.kind.to_string()).collect::<Vec<_>>(),host.kernel().state(h).map(|s|s.status()));
            std::fs::write(dir.join("debug.txt"),&dbg).unwrap();
            assert!(host.pending_device_effects()>0,"device request sent without receipt, {dbg}");
            std::fs::write(dir.join("settled"),"settled").unwrap();
            loop { std::thread::sleep(Duration::from_millis(50)); }
        }
        "macro_model" => {
            let transport=ScriptedTransport::new(vec![
                vec![Step::Event(TransportEvent::FunctionArgsDone{call_id:"macro-call".into(),name:"macro".into(),arguments:r#"{"id":"waitmac","args":[]}"#.into()}),Step::Event(TransportEvent::Completed{usage:None})],
                vec![Step::Block],
            ]);
            let mut cfg=config(&dir); cfg.tools.enabled=true;
            let device=Arc::new(RecordingDevice::new(scene("https://example.com/point",1,1)));
            let mut deps=HostDeps::new(device); deps.output=Arc::new(RecordingOutput::new()); deps.programs=registry(); deps.clock=Arc::new(ManualClock::new(NOW)); deps.model=Some(Arc::new(transport));
            let mut host=Host::try_new(cfg,deps).expect("open macro pending Host");
            let t1=host.register(0,Ring::Reactor,Rights::ALL,Arc::new(llm_flow_trigger(&["macro"],"invoke a model macro")),NOW).unwrap();
            let def:MacroDef=serde_json::from_value(macro_model_def()).expect("valid model macro definition");
            host.macro_runner_mut().publish_approved(def,NOW).expect("host trusts and publishes macro");
            host.macro_runner_mut().grant(None,Principal::Trigger(t1),"waitmac",1,Level::Use,NOW).expect("grant use to T1");
            for i in 0..500 { host.step(NOW+1+i*10); if host.scene().observed { break; } std::thread::sleep(Duration::from_millis(1)); }
            assert!(host.scene().observed,"macro worker observed scene");
            let started=host.deliver(Event::ExternalChannel{channel:"flow".into()},NOW+50_000); assert_eq!(started,1,"macro caller delivered");
            for i in 0..300 { host.step(NOW+60_000+i*1000); if host.bus().snapshot(0).iter().any(|e| e.kind==hyperreactor_kernel::obs::EventKind::Other("macro.model.request".into())) { break; } std::thread::sleep(Duration::from_millis(1)); }
            let snapshot=host.bus().snapshot(0);
            let ev=snapshot.iter().map(|e| (e.kind.to_string(),e.data.to_string())).collect::<Vec<_>>();
            std::fs::write(dir.join("debug.txt"),format!("{:?}",ev)).unwrap();
            assert!(host.bus().snapshot(0).iter().any(|e| e.kind==hyperreactor_kernel::obs::EventKind::Other("macro.model.request".into())),"macro ModelStep request is waiting on unfinished transport");
            std::fs::write(dir.join("settled"),"settled").unwrap();
            loop { std::thread::sleep(Duration::from_millis(50)); }
        }
        "midstep_model" => {
            let marker=dir.join("inside_stream");
            let transport=Arc::new(AbortInStream{marker});
            let mut host=open_point(&dir,"midstep_model",registry(),Some(transport),Arc::new(RecordingDevice::new(scene("https://example.com/point",1,1))));
            host.register(0,Ring::Reactor,Rights::ALL,Arc::new(llm_flow_trigger(&[],"abort mid-step after dispatch")),NOW).unwrap();
            for i in 0..500 { host.step(NOW+1+i*10); if host.scene().observed { break; } std::thread::sleep(Duration::from_millis(1)); }
            assert!(host.scene().observed,"midstep worker observed scene");
            let started=host.deliver(Event::ExternalChannel{channel:"flow".into()},NOW+50_000); assert_eq!(started,1,"midstep caller delivered");
            host.step(NOW+60_000);
            panic!("AbortInStream was not reached inside Host::step");
        }
        other => panic!("unknown recovery point {other}"),
    }
}

#[test]
fn real_child_kill_at_inflight_model_program_and_device_reports_without_replay() {
    let exe=std::env::current_exe().unwrap();
    for (point, expect_reason) in [("model","interrupted"),("program","abandoned"),("device","uncertain")] {
        let dir=std::env::temp_dir().join(format!("hr-recovery-point-{}-{point}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
        let mut child=std::process::Command::new(&exe).arg("--exact").arg("recovery_point_worker").arg("--nocapture").env("HR_RECOVERY_POINT_DIR",&dir).env("HR_RECOVERY_POINT_KIND",point).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn().expect("spawn inflight child");
        let deadline=Instant::now()+Duration::from_secs(15);
        while !dir.join("settled").exists() {
            if Instant::now()>deadline { let _=child.kill(); let out=child.wait_with_output().unwrap(); panic!("child {point} not settled: {}",String::from_utf8_lossy(&out.stderr)); }
            if let Ok(Some(status))=child.try_wait() { let out=child.wait_with_output().unwrap(); panic!("child {point} exited early {status}: {}",String::from_utf8_lossy(&out.stderr)); }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.kill().expect("hard kill in-flight child"); let _=child.wait();
        // Fresh Host: no old transport worker threads survive the OS process.
        let transport=ScriptedTransport::repeating(vec![Step::Block]);
        let mut host=open_point(&dir,point,registry(),Some(Arc::new(transport)),Arc::new(RecordingDevice::new(scene("https://example.com/point",1,1))));
        let report=host.recovery_report().expect("inflight recovery report").clone();
        let count=match expect_reason { "interrupted"=>report.interrupted.len(),"abandoned"=>report.abandoned.len(),"uncertain"=>report.uncertain.len(),_=>0 };
        assert!(count>=1,"{point}: report {expect_reason} must list inflight item once, got {report:?}");
        let listed=match expect_reason { "interrupted"=>&report.interrupted,"abandoned"=>&report.abandoned,_=>&report.uncertain };
        assert_eq!(listed.iter().filter(|i| i.id==listed[0].id).count(),1,"{point}: item listed exactly once");
        assert!(host.rounds().is_empty(),"{point}: no old round restored");
        assert_eq!(host.pending_device_effects(),0,"{point}: no old device effect restored");
        let h=host.harness().resolve("T1").unwrap(); assert_eq!(host.kernel().state(h).unwrap().status(),hyperreactor_kernel::contract::Status::Paused);
        let before=host.kernel().state(h).unwrap().fires(); host.step(NOW+50_000_000); assert_eq!(host.kernel().state(h).unwrap().fires(),before,"{point}: paused recovery does not reissue old work");
        host.resume_recovered(h).unwrap(); std::fs::write(dir.join("confirmed"),"confirmed").unwrap();
        drop(host); let _=std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn real_child_kill_while_macro_model_step_waits_reports_once_and_new_round_works() {
    let exe=std::env::current_exe().unwrap();
    let dir=std::env::temp_dir().join(format!("hr-recovery-point-macro-model-{}",std::process::id()));
    let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let mut child=std::process::Command::new(&exe).arg("--exact").arg("recovery_point_worker").arg("--nocapture")
        .env("HR_RECOVERY_POINT_DIR",&dir).env("HR_RECOVERY_POINT_KIND","macro_model")
        .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn().expect("spawn macro pending child");
    let deadline=Instant::now()+Duration::from_secs(20);
    while !dir.join("settled").exists() {
        if Instant::now()>deadline { let _=child.kill(); let out=child.wait_with_output().unwrap(); panic!("macro child did not settle: {}",String::from_utf8_lossy(&out.stderr)); }
        if let Ok(Some(status))=child.try_wait() { let out=child.wait_with_output().unwrap(); panic!("macro child exited early {status}: {}",String::from_utf8_lossy(&out.stderr)); }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().expect("hard kill while macro model step pending"); let _=child.wait();
    let transport=ScriptedTransport::new(vec![vec![Step::Event(TransportEvent::TextDelta("fresh after macro recovery".into())),Step::Event(TransportEvent::Completed{usage:None})]]);
    let mut host=open_point(&dir,"macro_model",registry(),Some(Arc::new(transport.clone())),Arc::new(RecordingDevice::new(scene("https://example.com/point",1,1))));
    let report=host.recovery_report().expect("macro pending recovery report").clone();
    let desc:Vec<_>=report.interrupted.iter().filter(|i| i.kind=="macro_model_step").collect();
    assert_eq!(desc.len(),1,"exactly one macro pending-model descriptor, got {report:?}");
    assert_eq!(desc[0].macro_id.as_deref(),Some("waitmac"));
    assert_eq!(desc[0].macro_version,Some(1));
    assert!(desc[0].round.is_some() && desc[0].round_root.is_some() && desc[0].trigger.is_some(),"macro descriptor carries round/root/trigger: {:?}",desc[0]);
    // The inner macro step is always the granular pending dispatch. Whether the
    // outer caller model_request is still in flight at the instant of the kill
    // depends on a real scheduling race: its Completed may already have cleared
    // that descriptor. Accept zero or one outer request, never a duplicate or a
    // coarse model_round/macro_invocation phantom.
    let outer:Vec<_>=report.interrupted.iter().filter(|i| i.kind=="model_request").collect();
    assert!(outer.len()<=1,"outer caller model dispatch appears at most once: {report:?}");
    if let Some(item)=outer.first(){ assert!(item.round.is_some() && item.round_root.is_some() && item.trigger.is_some() && item.epoch.is_some(),"outer descriptor metadata: {item:?}"); }
    assert_eq!(report.interrupted.len(), desc.len()+outer.len(),"only granular model dispatches, no coarse duplicates: {report:?}");
    assert!(report.interrupted.iter().all(|i| i.kind=="model_request" || i.kind=="macro_model_step"),"no other kind in interrupted: {report:?}");
    let ids:std::collections::BTreeSet<_>=report.interrupted.iter().map(|i| i.id.as_str()).collect(); assert_eq!(ids.len(),report.interrupted.len(),"every pending descriptor unique");
    assert!(report.abandoned.is_empty() && report.uncertain.is_empty(),"no phantom coarse abandoned/uncertain items: {report:?}");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(),"no old rounds/ghost restored");
    assert_eq!(host.pending_device_effects(),0,"no old device effects");
    assert_eq!(transport.requests().len(),0,"no old macro model request reissued on recovery");
    let t1=host.harness().resolve("T1").unwrap(); assert_eq!(host.kernel().state(t1).unwrap().status(),hyperreactor_kernel::contract::Status::Paused);
    let before_deliver=host.deliver(Event::ExternalChannel{channel:"flow".into()},NOW+70_000);
    host.step(NOW+71_000); assert_eq!(before_deliver,0,"paused recovery does not start old work"); assert_eq!(transport.requests().len(),0,"paused deliver issues no model request");
    host.resume_recovered(t1).unwrap();
    let started=host.deliver(Event::ExternalChannel{channel:"flow".into()},NOW+72_000); assert_eq!(started,1,"resumed T1 accepts a new round");
    let mut settled=false; for i in 0..4000 { host.step(NOW+73_000+i*1000); if transport.requests().len()>=1 && host.rounds().is_empty() && host.llm_rounds().is_empty() { settled=true; break; } std::thread::sleep(Duration::from_millis(1)); }
    assert!(settled,"new model round settles after recovery");
    assert_eq!(transport.requests().len(),1,"only the new caller request; no replay of the unfinished macro model request");
    assert!(host.bus().snapshot(0).iter().all(|e| e.kind!=hyperreactor_kernel::obs::EventKind::Other("macro.invoked".into()) && e.kind!=hyperreactor_kernel::obs::EventKind::Other("macro.model.request".into())),"old macro was not replayed");
    assert!(host.bus().snapshot(0).iter().any(|e| e.kind==hyperreactor_kernel::obs::EventKind::RoundCommitted && e.data["branch"]==json!(true)),"new round commits branch on the restored prefix; no old pending macro node was committed");
    drop(host); let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn real_child_mid_step_model_dispatch_crash_is_detected_from_write_ahead_and_not_replayed() {
    let exe=std::env::current_exe().unwrap();
    let dir=std::env::temp_dir().join(format!("hr-recovery-midstep-model-{}",std::process::id()));
    let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let mut child=std::process::Command::new(&exe).arg("--exact").arg("recovery_point_worker").arg("--nocapture")
        .env("HR_RECOVERY_POINT_DIR",&dir).env("HR_RECOVERY_POINT_KIND","midstep_model")
        .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn().expect("spawn mid-step crash child");
    let marker=dir.join("inside_stream"); let deadline=Instant::now()+Duration::from_secs(15);
    while !marker.exists() {
        if Instant::now()>deadline { let _=child.kill(); let out=child.wait_with_output().unwrap(); panic!("mid-step child never reached stream_into: {}",String::from_utf8_lossy(&out.stderr)); }
        if let Ok(Some(status))=child.try_wait() { let out=child.wait_with_output().unwrap(); panic!("mid-step child exited before dispatch marker {status}: {}",String::from_utf8_lossy(&out.stderr)); }
        std::thread::sleep(Duration::from_millis(10));
    }
    let status=child.wait().expect("wait for aborted mid-step child"); assert!(!status.success(),"child must die inside Host::step, not return normally: {status}");
    // The on-disk state was written by the granular dispatch write-ahead, not
    // by checkpoint_after_step (the process aborted inside transport.stream_into).
    let raw:serde_json::Value=serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let ds=raw["payload"]["pending"]["dispatches"].as_array().expect("granular dispatches persisted");
    assert_eq!(ds.len(),1,"one model_request descriptor persisted: {ds:?}");
    assert_eq!(ds[0]["kind"],"model_request");
    assert!(ds[0]["round"].is_u64() && ds[0]["round_root"].is_u64() && ds[0]["trigger"].is_object() && ds[0]["epoch"].is_u64(),"model descriptor has round/root/trigger/epoch: {ds:?}");
    assert!(raw["payload"]["pending"]["step_write_ahead"].is_null(),"granular descriptor replaced the coarse step barrier");
    assert!(raw["payload"]["pending"]["model_rounds"].as_array().unwrap().is_empty(),"coarse model_round suppressed to avoid a duplicate report");
    let transport=ScriptedTransport::new(vec![vec![Step::Event(TransportEvent::TextDelta("fresh after midstep crash".into())),Step::Event(TransportEvent::Completed{usage:None})]]);
    let mut host=open_point(&dir,"midstep_model",registry(),Some(Arc::new(transport.clone())),Arc::new(RecordingDevice::new(scene("https://example.com/point",1,1))));
    let report=host.recovery_report().expect("mid-step recovery report").clone();
    assert_eq!(report.interrupted.len(),1,"exactly one interrupted granular descriptor: {report:?}");
    let d=&report.interrupted[0];
    assert_eq!(d.kind,"model_request"); assert_eq!(d.id,ds[0]["id"].as_str().unwrap()); assert!(d.round_root.is_some() && d.trigger.is_some() && d.epoch.is_some());
    assert!(report.abandoned.is_empty() && report.uncertain.is_empty(),"no extra generic report items: {report:?}");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(),"no old mid-step round restored"); assert_eq!(transport.requests().len(),0,"old request not replayed");
    let t1=host.harness().resolve("T1").unwrap(); assert_eq!(host.kernel().state(t1).unwrap().status(),hyperreactor_kernel::contract::Status::Paused);
    assert_eq!(host.deliver(Event::ExternalChannel{channel:"flow".into()},NOW+70_000),0,"paused recovery ignores delivery"); host.step(NOW+71_000); assert_eq!(transport.requests().len(),0);
    host.resume_recovered(t1).unwrap(); assert_eq!(host.deliver(Event::ExternalChannel{channel:"flow".into()},NOW+72_000),1,"resumed new round accepted");
    let mut settled=false; for i in 0..4000 { host.step(NOW+73_000+i*1000); if transport.requests().len()>=1 && host.rounds().is_empty() && host.llm_rounds().is_empty() { settled=true; break; } std::thread::sleep(Duration::from_millis(1)); }
    assert!(settled,"new round settles after mid-step crash"); assert_eq!(transport.requests().len(),1,"only new request after resume");
    drop(host); let _=std::fs::remove_dir_all(&dir);
}

#[path = "recovery_process/support.rs"]
mod support;
pub use support::*;
#[path = "recovery_process/device_dispatch.rs"]
mod device_dispatch;
#[path = "recovery_process/combined_winner_late.rs"]
mod combined_winner_late;
#[path = "recovery_process/combined_late_applied.rs"]
mod combined_late_applied;
#[path = "recovery_process/combined_conflict_commit_matrix.rs"]
mod combined_conflict_commit_matrix;
#[path = "recovery_process/combined_recovery_edges.rs"]
mod combined_recovery_edges;
#[path = "recovery_process/combined_program_pending.rs"]
mod combined_program_pending;
#[path = "recovery_process/combined_program_applied.rs"]
mod combined_program_applied;
#[path = "recovery_process/combined_macro_pending.rs"]
mod combined_macro_pending;
#[path = "recovery_process/combined_macro_applied.rs"]
mod combined_macro_applied;
#[path = "recovery_process/combined_program_partial.rs"]
mod combined_program_partial;
#[path = "recovery_process/combined_macro_partial.rs"]
mod combined_macro_partial;
#[path = "recovery_process/combined_program_rejected.rs"]
mod combined_program_rejected;
#[path = "recovery_process/combined_model_partial.rs"]
mod combined_model_partial;
#[path = "recovery_process/combined_program_possible.rs"]
mod combined_program_possible;
#[path = "recovery_process/combined_macro_possible.rs"]
mod combined_macro_possible;
#[path = "recovery_process/combined_model_rejected.rs"]
mod combined_model_rejected;
#[path = "recovery_process/combined_macro_rejected.rs"]
mod combined_macro_rejected;
#[path = "recovery_process/combined_macro_returned.rs"]
mod combined_macro_returned;
#[path = "recovery_process/combined_program_rejected_end.rs"]
mod combined_program_rejected_end;
#[path = "recovery_process/combined_model_uncertain.rs"]
mod combined_model_uncertain;
#[path = "recovery_process/combined_program_uncertain_end.rs"]
mod combined_program_uncertain_end;
#[path = "recovery_process/combined_macro_uncertain.rs"]
mod combined_macro_uncertain;
#[path = "recovery_process/combined_model_possible.rs"]
mod combined_model_possible;
#[path = "recovery_process/combined_model_rejected_pending.rs"]
mod combined_model_rejected_pending;
#[path = "recovery_process/combined_model_applied_rejected.rs"]
mod combined_model_applied_rejected;
#[path = "recovery_process/combined_program_applied_rejected_end.rs"]
mod combined_program_applied_rejected_end;
#[path = "recovery_process/combined_program_applied_uncertain_end.rs"]
mod combined_program_applied_uncertain_end;
#[path = "recovery_process/combined_macro_applied_uncertain.rs"]
mod combined_macro_applied_uncertain;
#[path = "recovery_process/combined_model_applied_uncertain.rs"]
mod combined_model_applied_uncertain;
#[path = "recovery_process/combined_macro_applied_rejected.rs"]
mod combined_macro_applied_rejected;
#[path = "recovery_process/combined_program_rejected_rejected_end.rs"]
mod combined_program_rejected_rejected_end;
#[path = "recovery_process/combined_model_rejected_rejected.rs"]
mod combined_model_rejected_rejected;
#[path = "recovery_process/combined_macro_twice_returned.rs"]
mod combined_macro_twice_returned;
#[path = "recovery_process/combined_model_applied_applied.rs"]
mod combined_model_applied_applied;
#[path = "recovery_process/combined_program_rejected_applied_end.rs"]
mod combined_program_rejected_applied_end;
#[path = "recovery_process/combined_model_uncertain_pending.rs"]
mod combined_model_uncertain_pending;
#[path = "recovery_process/combined_model_rejected_applied.rs"]
mod combined_model_rejected_applied;
#[path = "recovery_process/combined_program_uncertain_applied_end.rs"]
mod combined_program_uncertain_applied_end;
#[path = "recovery_process/combined_program_uncertain_pending.rs"]
mod combined_program_uncertain_pending;
#[path = "recovery_process/combined_model_uncertain_applied.rs"]
mod combined_model_uncertain_applied;
#[path = "recovery_process/combined_model_uncertain_rejected.rs"]
mod combined_model_uncertain_rejected;
#[path = "recovery_process/combined_program_uncertain_rejected_end.rs"]
mod combined_program_uncertain_rejected_end;
#[path = "recovery_process/combined_program_rejected_uncertain_end.rs"]
mod combined_program_rejected_uncertain_end;
#[path = "recovery_process/combined_program_uncertain_uncertain_end.rs"]
mod combined_program_uncertain_uncertain_end;
#[path = "recovery_process/combined_program_applied_applied_end.rs"]
mod combined_program_applied_applied_end;
#[path = "recovery_process/combined_model_rejected_uncertain.rs"]
mod combined_model_rejected_uncertain;
#[path = "recovery_process/combined_model_uncertain_uncertain.rs"]
mod combined_model_uncertain_uncertain;
#[path = "recovery_process/combined_macro_twice_first_uncertain.rs"]
mod combined_macro_twice_first_uncertain;
#[path = "recovery_process/combined_macro_twice_first_rejected.rs"]
mod combined_macro_twice_first_rejected;
#[path = "recovery_process/combined_macro_twice_first_pending.rs"]
mod combined_macro_twice_first_pending;
#[path = "recovery_process/combined_macro_twice_first_possible.rs"]
mod combined_macro_twice_first_possible;
#[path = "recovery_process/combined_macro_twice_applied_possible.rs"]
mod combined_macro_twice_applied_possible;
#[path = "recovery_process/combined_model_applied_possible.rs"]
mod combined_model_applied_possible;
#[path = "recovery_process/combined_program_applied_possible.rs"]
mod combined_program_applied_possible;
#[path = "recovery_process/combined_program_rejected_possible.rs"]
mod combined_program_rejected_possible;
#[path = "recovery_process/combined_program_uncertain_possible.rs"]
mod combined_program_uncertain_possible;
#[path = "recovery_process/combined_model_rejected_possible.rs"]
mod combined_model_rejected_possible;
#[path = "recovery_process/combined_model_uncertain_possible.rs"]
mod combined_model_uncertain_possible;
#[path = "recovery_process/combined_macro_completed_applied_rejected.rs"]
mod combined_macro_completed_applied_rejected;
#[path = "recovery_process/combined_macro_completed_rejected.rs"]
mod combined_macro_completed_rejected;
#[path = "recovery_process/combined_macro_completed_returned.rs"]
mod combined_macro_completed_returned;
#[path = "recovery_process/combined_macro_completed_applied_uncertain.rs"]
mod combined_macro_completed_applied_uncertain;
#[path = "recovery_process/combined_macro_completed_uncertain.rs"]
mod combined_macro_completed_uncertain;
#[path = "recovery_process/combined_macro_completed_pending.rs"]
mod combined_macro_completed_pending;
#[path = "recovery_process/combined_macro_completed_step_returned.rs"]
mod combined_macro_completed_step_returned;
#[path = "recovery_process/combined_macro_step_pending.rs"]
mod combined_macro_step_pending;
#[path = "recovery_process/combined_macro_step_then_pending.rs"]
mod combined_macro_step_then_pending;
#[path = "recovery_process/combined_macro_step_applied_returned.rs"]
mod combined_macro_step_applied_returned;
#[path = "recovery_process/combined_macro_step_then_pending_open.rs"]
mod combined_macro_step_then_pending_open;
#[path = "recovery_process/combined_macro_step_then_rejected.rs"]
mod combined_macro_step_then_rejected;
#[path = "recovery_process/combined_macro_step_then_uncertain.rs"]
mod combined_macro_step_then_uncertain;
#[path = "recovery_process/combined_macro_step_then_rejected_open.rs"]
mod combined_macro_step_then_rejected_open;
#[path = "recovery_process/combined_macro_step_then_uncertain_open.rs"]
mod combined_macro_step_then_uncertain_open;
#[path = "recovery_process/combined_macro_step_then_applied_open.rs"]
mod combined_macro_step_then_applied_open;

// Static hygiene gate for the table-driven recovery families (#513). New
// archive-conflict commit scenarios must be rows in the single matrix file,
// reuse the shared `support.rs` helpers, register one parent test per row and
// keep the matching `docs/RECOVERY.md` entries. No production code is involved.
fn recovery_gate_defines_fn(source: &str, name: &str) -> bool {
    source.lines().any(|line| {
        let code = line.split("//").next().unwrap_or("").trim_start();
        let rest = [
            "pub(crate) fn ",
            "pub(super) fn ",
            "pub fn ",
            "async fn ",
            "unsafe fn ",
            "const fn ",
            "fn ",
        ]
        .iter()
        .find_map(|prefix| code.strip_prefix(prefix));
        let Some(rest) = rest else { return false };
        let Some(after) = rest.trim_start().strip_prefix(name) else { return false };
        after.trim_start().starts_with('(')
    })
}

fn recovery_gate_field(block: &str, field: &str) -> Vec<String> {
    let needle = format!("{field}: \"");
    block
        .lines()
        .filter_map(|line| {
            let start = line.find(&needle)? + needle.len();
            let rest = &line[start..];
            let end = rest.find('"')?;
            Some(rest[..end].to_string())
        })
        .collect()
}

fn recovery_gate_registered_tests(matrix: &str) -> Vec<String> {
    let marker = "\nconflict_window_tests!(\n";
    let start = matrix.find(marker).expect("conflict_window_tests! invocation") + marker.len();
    let rest = &matrix[start..];
    let end = rest.find("\n);").expect("conflict_window_tests! end");
    rest[..end]
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("//"))
        .map(|line| line.trim_end_matches(',').trim().to_string())
        .collect()
}

#[test]
fn recovery_family_static_gate() {
    use std::collections::BTreeSet;

    let kernel = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = kernel.join("tests/recovery_process");
    let mut files: Vec<String> = std::fs::read_dir(&dir)
        .expect("read recovery_process directory")
        .map(|entry| {
            entry
                .expect("read recovery_process entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.ends_with(".rs"))
        .collect();
    files.sort();
    let conflict_files: Vec<&str> = files
        .iter()
        .filter(|name| name.starts_with("combined_conflict_commit") && name.ends_with(".rs"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        conflict_files,
        vec!["combined_conflict_commit_matrix.rs"],
        "archive-conflict commit scenarios must stay in the single table-driven matrix file; do not add per-combination files"
    );

    // New recovery modules must reuse support.rs instead of copying its helpers.
    // #525 removed local helper copies from the other families; device_dispatch.rs keeps its
    // private until helper as an intentional exception.
    let legacy_local_helpers = ["device_dispatch.rs"];
    let shared_helpers = ["until", "wait_until", "deliver_flow", "click_tool", "temp_dir", "spawn_child", "fresh_transport", "assert_receipt_attribution"];
    for name in &files {
        if name == "support.rs" || legacy_local_helpers.contains(&name.as_str()) {
            continue;
        }
        let source = std::fs::read_to_string(dir.join(name)).expect("read recovery_process module");
        for helper in shared_helpers {
            assert!(
                !recovery_gate_defines_fn(&source, helper),
                "{name} defines a local `fn {helper}`; reuse the shared helper from support.rs"
            );
        }
    }

    // Every scenario row needs a unique test_name/env_key and its parent test registration.
    let matrix = std::fs::read_to_string(dir.join("combined_conflict_commit_matrix.rs"))
        .expect("read conflict matrix source")
        .replace("\r\n", "\n");
    let table_start = matrix.find("const SCENARIOS:").expect("SCENARIOS table");
    let rows_start = matrix[table_start..].find("&[").expect("SCENARIOS array start") + table_start + 2;
    let rows_end = matrix[rows_start..].find("\n];").expect("SCENARIOS array end") + rows_start;
    let table = &matrix[rows_start..rows_end];
    let test_names = recovery_gate_field(table, "test_name");
    let env_keys = recovery_gate_field(table, "env_key");
    assert!(!test_names.is_empty(), "SCENARIOS table has no rows");
    assert_eq!(env_keys.len(), test_names.len(), "each scenario row needs one env_key");
    let mut seen_names = BTreeSet::new();
    let mut seen_keys = BTreeSet::new();
    for name in &test_names {
        assert!(seen_names.insert(name.as_str()), "duplicate SCENARIOS test_name {name}");
    }
    for key in &env_keys {
        assert!(seen_keys.insert(key.as_str()), "duplicate SCENARIOS env_key {key}");
    }
    let registered = recovery_gate_registered_tests(&matrix);
    assert_eq!(
        registered.len(),
        test_names.len(),
        "every SCENARIOS row needs one conflict_window_tests! registration: rows={} registered={}",
        test_names.len(),
        registered.len()
    );
    let registered_set: BTreeSet<&str> = registered.iter().map(String::as_str).collect();
    assert_eq!(registered_set.len(), registered.len(), "duplicate conflict_window_tests! registration");
    let expected_set: BTreeSet<&str> = test_names.iter().map(String::as_str).collect();
    assert_eq!(registered_set, expected_set, "SCENARIOS rows and conflict_window_tests! entries differ");

    // The top-level test target must wire only the family matrix module.
    let root = std::fs::read_to_string(kernel.join("tests/recovery_process.rs")).expect("read recovery_process.rs");
    let entries: Vec<&str> = root
        .lines()
        .map(str::trim)
        .filter(|line| {
            line.starts_with("#[path = \"recovery_process/combined_conflict_commit")
                || line.starts_with("mod combined_conflict_commit")
        })
        .collect();
    assert_eq!(
        entries,
        vec![
            "#[path = \"recovery_process/combined_conflict_commit_matrix.rs\"]",
            "mod combined_conflict_commit_matrix;",
        ],
        "recovery_process.rs must register only the conflict matrix module"
    );

    // docs/RECOVERY.md must keep one family reference per scenario row and no old file paths.
    let docs = std::fs::read_to_string(kernel.join("../docs/RECOVERY.md"))
        .expect("read docs/RECOVERY.md")
        .replace("\r\n", "\n");
    let prefix = "combined_conflict_commit_";
    let mut matrix_refs = 0usize;
    let mut rest = docs.as_str();
    while let Some(pos) = rest.find(prefix) {
        let tail = &rest[pos + prefix.len()..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
            .unwrap_or(tail.len());
        let file = &tail[..end];
        assert_eq!(
            file, "matrix.rs",
            "docs/RECOVERY.md references a per-combination conflict file: {prefix}{file}"
        );
        matrix_refs += 1;
        rest = &tail[end..];
    }
    assert_eq!(
        matrix_refs,
        test_names.len() + 1,
        "docs/RECOVERY.md must keep the family header plus one entry per matrix scenario"
    );
    assert!(
        docs.contains(&format!("{} 个组合场景", test_names.len())),
        "docs/RECOVERY.md must record the {} matrix scenarios",
        test_names.len()
    );
    assert!(
        docs.contains(&format!("下列 {} 条均指向该家族文件", test_names.len())),
        "docs/RECOVERY.md must point all {} scenarios at the family file",
        test_names.len()
    );
}
