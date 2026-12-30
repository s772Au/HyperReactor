//! PHASE124 real-process tests for explicit hr-host goals apply --atomic.
use hyperreactor_kernel::host::goals::{*};
use serde_json::{json, Value};
use std::{fs, path::{Path, PathBuf}, process::{Command, Output}, time::SystemTime};
const OP:&str="operator"; const GOAL:&str="goal:phase124-atomic"; const NOW:u64=1_000_000;
fn temp(tag:&str)->PathBuf{let p=std::env::temp_dir().join(format!("hr-phase124-{tag}-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));let _=fs::remove_dir_all(&p);fs::create_dir_all(&p).unwrap();p}
fn def(operator:&str,version:u64,parent:Option<u64>)->GoalDefinition{
 let plan=EvaluationPlan{plan_id:"plan-phase124".into(),plan_version:1,evaluator:EvaluatorRef::Operator,criteria:vec![
  Criterion{id:"exact_ok".into(),statement:"operator attests exact".into(),required:true,rule:Rule::Exact{expected:true},evidence_requirements:EvidenceRequirements{min_refs:1,allowed_kinds:vec!["operator_attestation".into()],allowed_trust:vec!["operator_attested".into()],max_age_us:None,independent_of_candidate:false}},
  Criterion{id:"p95".into(),statement:"operator attests threshold".into(),required:true,rule:Rule::Threshold{metric:"p95_ms".into(),op:"<=".into(),value:100},evidence_requirements:EvidenceRequirements{min_refs:1,allowed_kinds:vec!["operator_attestation".into()],allowed_trust:vec!["operator_attested".into()],max_age_us:None,independent_of_candidate:false}}],
  acceptance_policy:AcceptancePolicy{mode:"operator_only".into(),auto_accept:false,authorized_acceptors:vec![operator.into()],require_all_required:true,require_single_report:true,max_report_age_us:None},protected_refs:None,plan_hash:String::new()};
 let plan=seal_plan(plan).expect("phase124 plan");let d=GoalDefinition{record_type:GOAL_DEFINITION.into(),goal_id:GOAL.into(),version,parent_version:parent,lineage:Lineage{parent_goal_id:None},created_at_us:NOW,created_by:operator.into(),origin:Origin{kind:"operator".into(),actor:operator.into(),ref_:None},owner:operator.into(),scope:Scope{namespace:"local".into(),entries:vec![]},objective:Objective{statement:"phase124 atomic batch goal".into(),deliverables:vec![Deliverable{id:"d1".into(),description:"deliverable".into(),required:true}],non_goals:None},evaluation:plan,budget:GoalBudget{max_iterations:1,max_active_wall_ms:1000,max_tokens:1,max_cost_micros:None,max_attempts_per_iteration:1,max_concurrent_bindings:1,max_no_progress_iterations:1},stop_conditions:Some(vec![]),definition_hash:String::new()};seal_definition(d).expect("sealed phase124 def")}
fn cmd(id:&str,actor:&str,rev:u64,epoch:Option<u64>,action:&str,payload:Value)->GoalCommandEnvelope{GoalCommandEnvelope{record_type:GOAL_COMMAND.into(),command_id:id.into(),actor:actor.into(),expected_revision:rev,expected_epoch:epoch,action:action.into(),payload}}
fn write_commands(path:&Path,cmds:&[GoalCommandEnvelope]){fs::write(path,serde_json::to_string(cmds).unwrap()).unwrap();}
fn run_goals(args:&[String])->Output{let mut c=Command::new(env!("CARGO_BIN_EXE_hr-host"));c.arg("goals").args(args);c.output().expect("spawn real hr-host goals")}
fn run_apply(db:&Path,file:&Path,atomic:bool)->Output{let mut a=vec!["apply".into(),"--db".into(),db.to_string_lossy().into_owned(),"--operator".into(),OP.into(),"--command-file".into(),file.to_string_lossy().into_owned()];if atomic{a.push("--atomic".into());}run_goals(&a)}
fn run_read(db:&Path,sub:&str)->Output{run_goals(&[sub.into(),"--db".into(),db.to_string_lossy().into_owned(),"--operator".into(),OP.into()])}
fn json_body(bytes:&[u8])->Value{let text=std::str::from_utf8(bytes).expect("CLI utf8");let start=text.find('{').expect("CLI JSON");serde_json::from_str(&text[start..]).expect("parse CLI JSON")}
fn ok_json(out:&Output)->Value{assert_eq!(out.status.code(),Some(0),"exit0 expected; stderr={}",String::from_utf8_lossy(&out.stderr));assert!(out.stderr.is_empty());json_body(&out.stdout)}
fn err_json(out:&Output)->Value{assert_eq!(out.status.code(),Some(2),"typed exit2 expected; stderr={}",String::from_utf8_lossy(&out.stderr));assert!(out.stdout.is_empty(),"failed atomic/non-atomic batch must not print success");let e=json_body(&out.stderr);assert_eq!(e["operation"],json!("goals"));assert_eq!(e["valid"],json!(false));assert!(e["error"]["code"].is_string()&&e["error"]["message"].is_string());e}
fn snap(path:&Path)->(Vec<u8>,String,u64,SystemTime){let bytes=fs::read(path).unwrap();let m=fs::metadata(path).unwrap();(bytes.clone(),hyperreactor_kernel::checkpoint::hex_bytes(&hyperreactor_kernel::native::sha256(&bytes)),m.len(),m.modified().unwrap())}
fn entries(dir:&Path)->Vec<String>{let mut v:Vec<String>=fs::read_dir(dir).unwrap().map(|e|e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n|n.starts_with("goals.sqlite")).collect();v.sort();v}
fn baseline(prefix:&str)->(PathBuf,PathBuf,PathBuf,Value) {
 let root=temp(prefix);let db=root.join("goals.sqlite");let file=root.join("baseline.json");
 write_commands(&file,&[cmd("a-create",OP,0,Some(0),"CreateProposal",serde_json::to_value(def(OP,1,None)).unwrap()),cmd("a-activate",OP,1,Some(0),"Activate",json!({"goal_id":GOAL,"version":1})),cmd("a-pause",OP,2,Some(1),"Pause",json!({"goal_id":GOAL,"version":1}))]);
 let j=ok_json(&run_apply(&db,&file,false));assert_eq!(j["atomic"],json!(false));assert_eq!(j["processed"].as_u64(),Some(3));
 (root,db,file,j)
}
fn evidence(id:&str,hex:char,rev:u64,epoch:u64)->GoalCommandEnvelope{cmd(&format!("a-ev-{id}"),OP,rev,Some(epoch),"RecordOperatorEvidence",json!({"goal_id":GOAL,"version":1,"evidence_id":id,"subject_hash":hex.to_string().repeat(64),"locator":{"kind":"host_ledger","id":format!("phase124-{id}")}}))}
fn accept(id:&str,report:&str,observed:i64,rev:u64,epoch:u64)->GoalCommandEnvelope{cmd(id,OP,rev,Some(epoch),"Accept",json!({"goal_id":GOAL,"version":1,"report_id":report,"evidence_ids":["ev-exact_ok","ev-p95"],"results":[{"criterion_id":"exact_ok","outcome":"pass","observed_int":80,"proof_refs":["ev-exact_ok"]},{"criterion_id":"p95","outcome":"pass","observed_int":observed,"metric":"p95_ms","proof_refs":["ev-p95"]}]}))}

#[test]
fn atomic_success_commits_full_lifecycle_and_idempotent_replay_or_mixed_replay_is_identical_and_verified(){
 let root=temp("success");let db=root.join("goals.sqlite");let f=root.join("atomic-full.json");
 let full=vec![
  cmd("a-create",OP,0,Some(0),"CreateProposal",serde_json::to_value(def(OP,1,None)).unwrap()),
  cmd("a-activate",OP,1,Some(0),"Activate",json!({"goal_id":GOAL,"version":1})),
  cmd("a-pause",OP,2,Some(1),"Pause",json!({"goal_id":GOAL,"version":1})),
  cmd("a-resume",OP,3,Some(2),"Resume",json!({"goal_id":GOAL,"version":1})),
  evidence("ev-exact_ok",'a',4,3), evidence("ev-p95",'b',4,3),
  accept("a-accept","report-atomic-full",80,4,3),
 ];
 write_commands(&f,&full);
 let j=ok_json(&run_apply(&db,&f,true));assert_eq!(j["atomic"],json!(true));assert_eq!(j["valid"],json!(true));assert_eq!(j["processed"].as_u64(),Some(7));assert_eq!(j["results"].as_array().unwrap().len(),7);assert_eq!(j["results"][6]["result"]["status"],json!("achieved"));assert_eq!(j["results"][6]["result"]["standing"],json!(true));
 let st=ok_json(&run_read(&db,"status"));assert_eq!(st["states"].as_array().unwrap().len(),1);assert_eq!(st["states"][0]["status"],json!("achieved"));assert_eq!(st["states"][0]["revision"].as_u64(),Some(5));assert_eq!(st["states"][0]["epoch"].as_u64(),Some(4));assert_eq!(st["states"][0]["standing"],json!(true));let l=&st["ledger"];assert_eq!(l["goals"].as_u64(),Some(1));assert_eq!(l["versions"].as_u64(),Some(1));assert_eq!(l["evidence_records"].as_u64(),Some(2));assert_eq!(l["manifests"].as_u64(),Some(1));assert_eq!(l["reports"].as_u64(),Some(1));assert_eq!(l["acceptances"].as_u64(),Some(1));assert_eq!(l["state_records"].as_u64(),Some(5));assert_eq!(l["commands"].as_u64(),Some(7));assert_eq!(l["audit_events"].as_u64(),Some(7));let v=ok_json(&run_read(&db,"verify"));assert_eq!(v["valid"],json!(true));assert_eq!(v["ledger"],st["ledger"]);
 let before_replay=snap(&db);let dir_before=entries(&root);
 // Entire successful atomic batch replayed atomically in a new process: all stored results identical, no new rows/audits/bytes.
 let replay=ok_json(&run_apply(&db,&f,true));assert_eq!(replay["atomic"],json!(true));assert_eq!(replay["processed"].as_u64(),Some(7));assert_eq!(replay["results"],j["results"]);let st2=ok_json(&run_read(&db,"status"));assert_eq!(st2["ledger"],st["ledger"]);assert_eq!(st2["states"],st["states"]);assert_eq!(snap(&db),before_replay,"pure idempotent atomic replay leaves DB bytes/hash/len/mtime unchanged");assert_eq!(entries(&root),dir_before,"no leftover sidecars after idempotent atomic replay");
 // Atomic mixed replay + new commands in one transaction: first replay result is byte-for-byte equal stored result; new invalidate/resume commit together.
 let mixed=root.join("atomic-mixed.json");write_commands(&mixed,&[full[0].clone(),cmd("a-invalidate",OP,5,Some(4),"InvalidateAcceptance",json!({"goal_id":GOAL,"version":1,"reason":"operator_reconsideration"})),cmd("a-resume-2",OP,6,Some(5),"Resume",json!({"goal_id":GOAL,"version":1}))]);
 let mj=ok_json(&run_apply(&db,&mixed,true));assert_eq!(mj["atomic"],json!(true));assert_eq!(mj["processed"].as_u64(),Some(3));assert_eq!(mj["results"][0],j["results"][0],"replayed existing command returns exact stored result inside mixed atomic batch");assert_eq!(mj["results"][1]["result"]["status"],json!("paused"));assert_eq!(mj["results"][1]["result"]["reason"],json!("operator_reconsideration"));assert_eq!(mj["results"][2]["result"]["goal_id"],json!(GOAL));
 let st3=ok_json(&run_read(&db,"status"));let ls=&st3["ledger"];assert_eq!(ls["commands"].as_u64(),Some(9),"replay adds no command row; invalidate+resume add exactly2");assert_eq!(ls["audit_events"].as_u64(),Some(9));assert_eq!(ls["state_records"].as_u64(),Some(7));assert_eq!(ls["invalidations"].as_u64(),Some(1));assert_eq!(st3["states"][0]["status"],json!("active"));assert_eq!(st3["states"][0]["revision"].as_u64(),Some(7));assert_eq!(st3["states"][0]["epoch"].as_u64(),Some(6));assert_eq!(ok_json(&run_read(&db,"verify"))["valid"],json!(true));
 let _=fs::remove_dir_all(&root);
}

#[test]
fn atomic_mixed_success_then_failure_cas_invalid_definition_accept_and_id_conflict_roll_back_all_and_keep_db_bytes_counts_state_audit_identical(){
    let (root, db, _base_file, _base_j) = baseline("rollback");
    let base_snap = snap(&db);
    let base_dir = entries(&root);
    let base_status = ok_json(&run_read(&db, "status"));
    assert_eq!(base_status["states"][0]["status"], json!("paused"));
    assert_eq!(base_status["ledger"]["commands"].as_u64(), Some(3));
    assert_eq!(base_status["ledger"]["audit_events"].as_u64(), Some(3));
 let cases:Vec<(&str,Vec<GoalCommandEnvelope>,usize,&str)>=vec![
  ("cas-after-resume",vec![cmd("r-resume",OP,3,Some(2),"Resume",json!({"goal_id":GOAL,"version":1})),cmd("r-pause-wrong-rev",OP,99,Some(3),"Pause",json!({"goal_id":GOAL,"version":1}))],1,"cas_conflict"),
  ("accept-wrong-threshold-after-successes",vec![cmd("r2-resume",OP,3,Some(2),"Resume",json!({"goal_id":GOAL,"version":1})),evidence("ev-exact_ok",'c',4,3),evidence("ev-p95",'d',4,3),accept("r2-accept","report-bad-atomic",120,4,3)],3,"acceptance_rejected"),
  ("invalid-definition-after-success",vec![cmd("r3-resume",OP,3,Some(2),"Resume",json!({"goal_id":GOAL,"version":1})),cmd("r3-create-v2",OP,4,Some(3),"CreateProposal",{let mut d=def(OP,2,Some(1));d.evaluation.acceptance_policy.auto_accept=true;d.definition_hash=goal_definition_hash(&d).unwrap();serde_json::to_value(&d).unwrap()})],1,"g1_recuse"),
  ("invalid-definition-first",vec![cmd("r4-create-bad",OP,3,Some(2),"CreateProposal",{let mut d=def(OP,1,None);d.evaluation.acceptance_policy.auto_accept=true;d.definition_hash=goal_definition_hash(&d).unwrap();serde_json::to_value(&d).unwrap()})],0,"g1_recuse"),
  ("replay-existing-then-id-conflict",vec![base_j_commands_first(),cmd("r5-resume",OP,3,Some(2),"Resume",json!({"goal_id":GOAL,"version":1})),cmd("a-activate",OP,4,Some(3),"Pause",json!({"goal_id":GOAL,"version":1}))],2,"command_id_conflict"),
 ];
 for (name,cmds,failed_index,expected_code) in cases {
   let f=root.join(format!("{name}.json"));write_commands(&f,&cmds);
   let out=run_apply(&db,&f,true);let e=err_json(&out);assert_eq!(e["atomic"],json!(true),"{name}");assert_eq!(e["rolled_back"],json!(true),"{name}");assert_eq!(e["processed"].as_u64(),Some(0),"{name}: no partial processed count");assert_eq!(e["failed_index"].as_u64(),Some(failed_index as u64),"{name}");assert_eq!(e["error"]["code"],json!(expected_code),"{name}: {e}");
   assert_eq!(snap(&db),base_snap,"{name}: DB bytes/hash/len/mtime must be identical after atomic rollback");assert_eq!(entries(&root),base_dir,"{name}: no leftover DB sidecars");assert_eq!(ok_json(&run_read(&db,"status")),base_status,"{name}: counts/state/commands/audit unchanged and ledger verifies");
   assert_eq!(ok_json(&run_read(&db,"verify"))["valid"],json!(true),"{name}: verify valid baseline");
 }
 // Default (no --atomic) still sequentially commits prior successes: create succeeds, activate with stale CAS fails, DB/state/audit partial remains; default marker false.
 let root2=temp("default");let db2=root2.join("goals.sqlite");let f2=root2.join("default.json");write_commands(&f2,&[cmd("d-create",OP,0,Some(0),"CreateProposal",serde_json::to_value(def(OP,1,None)).unwrap()),cmd("d-activate-wrong",OP,99,Some(0),"Activate",json!({"goal_id":GOAL,"version":1}))]);
 let e=err_json(&run_apply(&db2,&f2,false));assert_eq!(e["atomic"],json!(false));assert_eq!(e["processed"].as_u64(),Some(1));assert_eq!(e["failed_index"].as_u64(),Some(1));assert_eq!(e["error"]["code"],json!("cas_conflict"));let st=ok_json(&run_read(&db2,"status"));assert_eq!(st["states"][0]["status"],json!("proposed"));assert_eq!(st["ledger"]["commands"].as_u64(),Some(1));assert_eq!(st["ledger"]["audit_events"].as_u64(),Some(1));assert_eq!(st["ledger"]["state_records"].as_u64(),Some(1));
 // --atomic is explicitly apply-only and not duplicated; invalid args typed before any DB open.
 let v=run_goals(&["verify".into(),"--db".into(),db.to_string_lossy().into_owned(),"--operator".into(),OP.into(),"--atomic".into()]);let ev=err_json(&v);assert_eq!(ev["error"]["code"],json!("invalid_argument"));assert_eq!(snap(&db),base_snap);
 let dup=root.join("dup-atomic.json");write_commands(&dup,&[cmd("z1",OP,0,Some(0),"CreateProposal",serde_json::to_value(def(OP,1,None)).unwrap())]);let o=run_goals(&["apply".into(),"--db".into(),db.to_string_lossy().into_owned(),"--operator".into(),OP.into(),"--command-file".into(),dup.to_string_lossy().into_owned(),"--atomic".into(),"--atomic".into()]);let ev=err_json(&o);assert_eq!(ev["error"]["code"],json!("invalid_argument"));assert!(!String::from_utf8_lossy(&o.stderr).contains("goals.sqlite"));assert_eq!(snap(&db),base_snap);
    for dir in [root, root2] {
        fs::remove_dir_all(dir).expect("remove the atomic goals CLI fixture");
    }
}
#[test]
fn atomic_restart_recovery_is_prebatch_committed_and_fresh_db_invalid_rolls_back_rows_but_keeps_empty_schema(){
 // Pre-batch restart recovery is separate committed audit/state, not rolled back by a failed atomic batch.
 let root=temp("restart-boundary");let db=root.join("goals.sqlite");let active_file=root.join("active.json");write_commands(&active_file,&[cmd("rb-create",OP,0,Some(0),"CreateProposal",serde_json::to_value(def(OP,1,None)).unwrap()),cmd("rb-activate",OP,1,Some(0),"Activate",json!({"goal_id":GOAL,"version":1}))]);assert_eq!(ok_json(&run_apply(&db,&active_file,false))["processed"].as_u64(),Some(2));assert_eq!(ok_json(&run_read(&db,"status"))["states"][0]["status"],json!("active"));
 let fail_file=root.join("fail-after-restart.json");write_commands(&fail_file,&[cmd("rb-resume-wrong",OP,3,Some(3),"Resume",json!({"goal_id":GOAL,"version":1}))]);let out=run_apply(&db,&fail_file,true);let e=err_json(&out);assert_eq!(e["atomic"],json!(true));assert_eq!(e["rolled_back"],json!(true));assert_eq!(e["processed"].as_u64(),Some(0));assert_eq!(e["failed_index"].as_u64(),Some(0));assert_eq!(e["error"]["code"],json!("cas_epoch_conflict"));let st=ok_json(&run_read(&db,"status"));assert_eq!(st["states"][0]["status"],json!("paused"));assert_eq!(st["states"][0]["status_reason"],json!("restart_recovery"));assert_eq!(st["states"][0]["revision"].as_u64(),Some(3));assert_eq!(st["states"][0]["epoch"].as_u64(),Some(2));assert_eq!(st["ledger"]["commands"].as_u64(),Some(2),"failed batch added no command");assert_eq!(st["ledger"]["audit_events"].as_u64(),Some(3),"only pre-batch RestartPause remains");assert_eq!(st["ledger"]["state_records"].as_u64(),Some(3));assert_eq!(ok_json(&run_read(&db,"verify"))["valid"],json!(true));
 // Brand-new path: schema initialization happens before the atomic transaction; invalid rows roll back completely but empty schema DB remains (documented pre-batch effect).
 let root2=temp("fresh-rollback");let db2=root2.join("goals.sqlite");assert!(!db2.exists());let bad=root2.join("bad-first.json");let mut d=def(OP,1,None);d.evaluation.acceptance_policy.auto_accept=true;d.definition_hash=goal_definition_hash(&d).unwrap();write_commands(&bad,&[cmd("rb-bad-create",OP,0,Some(0),"CreateProposal",serde_json::to_value(&d).unwrap())]);let e=err_json(&run_apply(&db2,&bad,true));assert_eq!(e["atomic"],json!(true));assert_eq!(e["rolled_back"],json!(true));assert_eq!(e["processed"].as_u64(),Some(0));assert_eq!(e["failed_index"].as_u64(),Some(0));assert_eq!(e["error"]["code"],json!("g1_recuse"));assert!(db2.exists(),"opening missing DB initialized empty schema before transaction");let st=ok_json(&run_read(&db2,"status"));assert_eq!(st["valid"],json!(true));assert_eq!(st["states"].as_array().unwrap().len(),0);for k in ["goals","versions","evidence_records","manifests","reports","acceptances","invalidations","state_records","commands","audit_events"]{assert_eq!(st["ledger"][k].as_u64(),Some(0),"fresh failed atomic batch leaves zero {k}");}
    for dir in [root, root2] {
        fs::remove_dir_all(dir).expect("remove the atomic goals CLI fixture");
    }
}

/// First baseline command identical to the c-create stored in baseline (for atomic replay-inside-failing-batch).
fn base_j_commands_first()->GoalCommandEnvelope{cmd("a-create",OP,0,Some(0),"CreateProposal",serde_json::to_value(def(OP,1,None)).unwrap())}

#[test]
fn atomic_single_object_command_roundtrips_and_rolls_back_with_typed_errors() {
    let root = temp("single-object");
    let db = root.join("goals.sqlite");
    let file = root.join("single.json");
    let create = cmd(
        "s-create",
        OP,
        0,
        Some(0),
        "CreateProposal",
        serde_json::to_value(def(OP, 1, None)).unwrap(),
    );
    fs::write(&file, serde_json::to_string(&create).unwrap()).unwrap();
    let j = ok_json(&run_apply(&db, &file, true));
    assert_eq!(j["atomic"], json!(true));
    assert_eq!(j["valid"], json!(true));
    assert_eq!(j["processed"].as_u64(), Some(1));
    assert_eq!(j["results"].as_array().unwrap().len(), 1);
    assert_eq!(j["results"][0]["result"]["status"], json!("proposed"));
    let st = ok_json(&run_read(&db, "status"));
    assert_eq!(st["states"][0]["goal_id"], json!(GOAL));
    assert_eq!(st["states"][0]["revision"].as_u64(), Some(1));
    assert_eq!(st["states"][0]["epoch"].as_u64(), Some(0));
    assert_eq!(st["ledger"]["goals"].as_u64(), Some(1));
    assert_eq!(st["ledger"]["commands"].as_u64(), Some(1));
    assert_eq!(st["ledger"]["audit_events"].as_u64(), Some(1));
    let before_replay = snap(&db);
    let dir_before = entries(&root);
    let replay = ok_json(&run_apply(&db, &file, true));
    assert_eq!(
        replay["results"], j["results"],
        "single-object replay returns the stored result"
    );
    assert_eq!(
        snap(&db),
        before_replay,
        "idempotent single-object atomic replay leaves DB bytes/hash/len/mtime unchanged"
    );
    assert_eq!(
        entries(&root),
        dir_before,
        "idempotent single-object replay leaves no sidecars"
    );
    let bad = root.join("single-fail.json");
    let stale = cmd(
        "s-activate-stale",
        OP,
        99,
        Some(0),
        "Activate",
        json!({"goal_id": GOAL, "version": 1}),
    );
    fs::write(&bad, serde_json::to_string(&stale).unwrap()).unwrap();
    let out = run_apply(&db, &bad, true);
    let e = err_json(&out);
    assert_eq!(e["atomic"], json!(true));
    assert_eq!(e["rolled_back"], json!(true));
    assert_eq!(e["processed"].as_u64(), Some(0));
    assert_eq!(e["failed_index"].as_u64(), Some(0));
    assert_eq!(
        e["error"]["code"],
        json!("cas_conflict"),
        "single-object atomic failure is typed: {e}"
    );
    assert_eq!(
        snap(&db),
        before_replay,
        "failed single-object atomic batch rolls back and leaves DB bytes unchanged"
    );
    assert_eq!(ok_json(&run_read(&db, "verify"))["valid"], json!(true));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn read_only_verify_and_status_refuse_wal_sidecar_as_ledger_busy_without_mutation() {
    let (root, db, _base_file, base_j) = baseline("wal-sidecar");
    assert_eq!(base_j["processed"].as_u64(), Some(3));
    let base_snap = snap(&db);
    let base_status = ok_json(&run_read(&db, "status"));
    assert_eq!(base_status["states"][0]["status"], json!("paused"));
    let wal = root.join("goals.sqlite-wal");
    let sentinel = b"phase124-wal-sidecar-sentinel".to_vec();
    fs::write(&wal, &sentinel).unwrap();
    let expected_entries = vec!["goals.sqlite".to_owned(), "goals.sqlite-wal".to_owned()];
    for sub in ["verify", "status"] {
        let out = run_read(&db, sub);
        let e = err_json(&out);
        assert_eq!(e["error"]["code"], json!("ledger_busy"), "{sub}: {e}");
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(
            !text.contains("goals.sqlite") && !text.contains("phase124-wal-sidecar-sentinel"),
            "{sub}: sidecar refusal must not echo the path or sidecar bytes: {text}"
        );
        assert_eq!(
            snap(&db),
            base_snap,
            "{sub}: read-only refusal leaves ledger bytes/hash/len/mtime unchanged"
        );
        assert_eq!(
            fs::read(&wal).unwrap(),
            sentinel,
            "{sub}: sidecar bytes are untouched"
        );
        assert_eq!(
            entries(&root),
            expected_entries,
            "{sub}: refusal creates no lock or extra sidecar files"
        );
    }
    let filtered = run_goals(&[
        "status".into(),
        "--db".into(),
        db.to_string_lossy().into_owned(),
        "--operator".into(),
        OP.into(),
        "--goal".into(),
        GOAL.into(),
    ]);
    assert_eq!(err_json(&filtered)["error"]["code"], json!("ledger_busy"));
    fs::remove_file(&wal).unwrap();
    assert_eq!(
        ok_json(&run_read(&db, "status")),
        base_status,
        "removing the WAL sidecar restores the read-only result"
    );
    assert_eq!(
        snap(&db),
        base_snap,
        "read-only recovery after sidecar removal still leaves bytes unchanged"
    );
    let _ = fs::remove_dir_all(&root);
}
