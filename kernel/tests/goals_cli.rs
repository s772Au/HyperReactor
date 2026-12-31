//! PHASE122 real-process tests for the offline hr-host goals operator CLI.
use hyperreactor_kernel::host::goals::{*};
use serde_json::{json, Value};
use std::{fs, path::{Path, PathBuf}, process::{Command, Output}, time::SystemTime};
const OP: &str = "operator";
const GOAL: &str = "goal:phase122-cli";
const NOW: u64 = 1_000_000;
fn temp(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("hr-phase122-{tag}-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let _ = fs::remove_dir_all(&p); fs::create_dir_all(&p).unwrap(); p
}
fn def(operator: &str, version: u64, parent: Option<u64>) -> GoalDefinition {
    let plan = EvaluationPlan { plan_id: "plan-phase122".into(), plan_version: 1, evaluator: EvaluatorRef::Operator, criteria: vec![
        Criterion { id: "exact_ok".into(), statement: "operator attests exact criterion".into(), required: true, rule: Rule::Exact { expected: true }, evidence_requirements: EvidenceRequirements { min_refs: 1, allowed_kinds: vec!["operator_attestation".into()], allowed_trust: vec!["operator_attested".into()], max_age_us: None, independent_of_candidate: false } },
        Criterion { id: "p95".into(), statement: "operator attests p95 threshold".into(), required: true, rule: Rule::Threshold { metric: "p95_ms".into(), op: "<=".into(), value: 100 }, evidence_requirements: EvidenceRequirements { min_refs: 1, allowed_kinds: vec!["operator_attestation".into()], allowed_trust: vec!["operator_attested".into()], max_age_us: None, independent_of_candidate: false } },
    ], acceptance_policy: AcceptancePolicy { mode: "operator_only".into(), auto_accept: false, authorized_acceptors: vec![operator.into()], require_all_required: true, require_single_report: true, max_report_age_us: None }, protected_refs: None, plan_hash: String::new() };
    let plan = seal_plan(plan).expect("valid phase122 plan");
    let d = GoalDefinition { record_type: GOAL_DEFINITION.into(), goal_id: GOAL.into(), version, parent_version: parent, lineage: Lineage { parent_goal_id: None }, created_at_us: NOW, created_by: operator.into(), origin: Origin { kind: "operator".into(), actor: operator.into(), ref_: None }, owner: operator.into(), scope: Scope { namespace: "local".into(), entries: vec![] }, objective: Objective { statement: "offline cli goal".into(), deliverables: vec![Deliverable { id: "d1".into(), description: "deliverable".into(), required: true }], non_goals: None }, evaluation: plan, budget: GoalBudget { max_iterations: 1, max_active_wall_ms: 1000, max_tokens: 1, max_cost_micros: None, max_attempts_per_iteration: 1, max_concurrent_bindings: 1, max_no_progress_iterations: 1 }, stop_conditions: Some(vec![]), definition_hash: String::new() };
    seal_definition(d).expect("valid sealed phase122 definition")
}
fn cmd(id: &str, actor: &str, rev: u64, epoch: Option<u64>, action: &str, payload: Value) -> GoalCommandEnvelope {
    GoalCommandEnvelope { record_type: GOAL_COMMAND.into(), command_id: id.into(), actor: actor.into(), expected_revision: rev, expected_epoch: epoch, action: action.into(), payload }
}
fn write_commands(path: &Path, cmds: &[GoalCommandEnvelope]) { fs::write(path, serde_json::to_string(cmds).unwrap()).unwrap(); }
fn run_goals(args: &[String]) -> Output { let mut c = Command::new(env!("CARGO_BIN_EXE_hr-host")); c.arg("goals").args(args); c.output().expect("spawn real hr-host goals") }
fn run_apply(db: &Path, operator: &str, file: &Path) -> Output {
    run_goals(&["apply".into(), "--db".into(), db.to_string_lossy().into_owned(), "--operator".into(), operator.into(), "--command-file".into(), file.to_string_lossy().into_owned()])
}
fn run_read(db: &Path, operator: &str, sub: &str, extra: &[String]) -> Output {
    let mut a = vec![sub.into(), "--db".into(), db.to_string_lossy().into_owned(), "--operator".into(), operator.into()]; a.extend(extra.iter().cloned()); run_goals(&a)
}
fn json_body(bytes: &[u8]) -> Value { let text = std::str::from_utf8(bytes).expect("CLI utf8"); let start = text.find('{').expect("CLI JSON object"); serde_json::from_str(&text[start..]).expect("parse CLI JSON") }
fn ok_json(out: &Output) -> Value { assert_eq!(out.status.code(), Some(0), "expected exit0; stderr={}", String::from_utf8_lossy(&out.stderr)); assert!(out.stderr.is_empty(), "success stderr: {}", String::from_utf8_lossy(&out.stderr)); json_body(&out.stdout) }
fn typed_error(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(2), "expected typed exit2; stderr={}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stdout.is_empty(), "failed CLI must not print a success summary: {}", String::from_utf8_lossy(&out.stdout));
    let e = json_body(&out.stderr); assert_eq!(e["operation"], json!("goals")); assert_eq!(e["valid"], json!(false)); assert!(e["error"]["message"].is_string()); e["error"]["code"].as_str().expect("typed error code").to_owned()
}
#[derive(Debug)]
struct Snap(String, String, u64, SystemTime);
fn snap(path: &Path) -> Snap { let bytes = fs::read(path).unwrap(); let m = fs::metadata(path).unwrap(); Snap(hyperreactor_kernel::checkpoint::hex_bytes(&hyperreactor_kernel::native::sha256(&bytes)), hyperreactor_kernel::checkpoint::hex_bytes(&hyperreactor_kernel::native::sha256(&bytes)), m.len(), m.modified().unwrap()) }
impl PartialEq for Snap { fn eq(&self, o: &Self) -> bool { self.0 == o.0 && self.1 == o.1 && self.2 == o.2 && self.3 == o.3 } }
fn evidence(goal: &str, version: u64, id: &str, byte: char, rev: u64, epoch: u64) -> GoalCommandEnvelope {
    cmd(&format!("c-{id}"), OP, rev, Some(epoch), "RecordOperatorEvidence", json!({"goal_id":goal,"version":version,"evidence_id":id,"subject_hash":byte.to_string().repeat(64),"locator":{"kind":"host_ledger","id":format!("operator-note-{id}")}}))
}
fn accept_cmd(goal: &str, version: u64, report: &str, rev: u64, epoch: u64) -> GoalCommandEnvelope {
    cmd("c-accept-cli", OP, rev, Some(epoch), "Accept", json!({
        "goal_id":goal,"version":version,"report_id":report,"evidence_ids":["ev-exact_ok","ev-p95"],
        "results":[
            {"criterion_id":"exact_ok","outcome":"pass","observed_int":80,"proof_refs":["ev-exact_ok"]},
            {"criterion_id":"p95","outcome":"pass","observed_int":80,"metric":"p95_ms","proof_refs":["ev-p95"]}
        ]
    }))
}

#[test]
fn real_hr_host_goals_full_offline_lifecycle_cas_idempotence_readonly_and_restart() {
    let root = temp("lifecycle"); let db = root.join("goals.sqlite"); let c1 = root.join("batch1.json"); let c2 = root.join("batch2.json");
    let batch1 = vec![
        cmd("c-create", OP, 0, Some(0), "CreateProposal", serde_json::to_value(def(OP,1,None)).unwrap()),
        cmd("c-activate", OP, 1, Some(0), "Activate", json!({"goal_id":GOAL,"version":1})),
        cmd("c-pause", OP, 2, Some(1), "Pause", json!({"goal_id":GOAL,"version":1})),
        cmd("c-resume", OP, 3, Some(2), "Resume", json!({"goal_id":GOAL,"version":1})),
    ];
    write_commands(&c1, &batch1);
    let out1 = run_apply(&db, OP, &c1); let j1 = ok_json(&out1); assert_eq!(j1["valid"], json!(true)); assert_eq!(j1["read_only"], json!(false)); assert_eq!(j1["processed"].as_u64(), Some(4)); assert_eq!(j1["results"][0]["result"]["status"], json!("proposed")); assert_eq!(j1["results"][0]["result"]["epoch"].as_u64(), Some(0)); assert_eq!(j1["results"][1]["result"]["goal_id"], json!(GOAL));
    let stdout_text = String::from_utf8_lossy(&out1.stdout).into_owned(); let db_text = db.to_string_lossy().into_owned(); assert!(!stdout_text.contains(&db_text) && !stdout_text.contains("goals.sqlite"), "success output must not echo DB path");
    // Read-only status/verify see the live active state WITHOUT auto-pause or mutating DB bytes/mtime.
    let before_read = snap(&db); let root_entries_before = { let mut v: Vec<String> = fs::read_dir(&root).unwrap().map(|e|e.unwrap().file_name().to_string_lossy().into_owned()).collect(); v.sort(); v };
    let v1 = run_read(&db, OP, "verify", &[]); let jv = ok_json(&v1); assert_eq!(jv["read_only"], json!(true)); assert_eq!(jv["valid"], json!(true)); assert_eq!(jv["ledger"]["schema_version"].as_u64(), Some(2)); assert_eq!(jv["ledger"]["goals"].as_u64(), Some(1)); assert_eq!(jv["ledger"]["versions"].as_u64(), Some(1)); assert_eq!(jv["ledger"]["state_records"].as_u64(), Some(4)); assert_eq!(jv["ledger"]["commands"].as_u64(), Some(4)); assert_eq!(jv["ledger"]["audit_events"].as_u64(), Some(4)); assert!(String::from_utf8_lossy(&v1.stdout).find("{").is_some()); assert!(!String::from_utf8_lossy(&v1.stdout).contains("goals.sqlite"));
    let st1 = run_goals(&["status".into(),"--db".into(),db.to_string_lossy().into_owned(),"--operator".into(),OP.into()]); let js = ok_json(&st1); assert_eq!(js["states"].as_array().unwrap().len(), 1); assert_eq!(js["states"][0]["goal_id"], json!(GOAL)); assert_eq!(js["states"][0]["status"], json!("active")); assert_eq!(js["states"][0]["revision"].as_u64(), Some(4)); assert_eq!(js["states"][0]["epoch"].as_u64(), Some(3)); assert_eq!(js["states"][0]["standing"], json!(false));
    assert_eq!(snap(&db), before_read, "read-only verify/status must not change DB bytes/hash/len/mtime"); assert_eq!({let mut v:Vec<String>=fs::read_dir(&root).unwrap().map(|e|e.unwrap().file_name().to_string_lossy().into_owned()).collect();v.sort();v}, root_entries_before, "read-only commands create no lock/WAL/new files");
    // Idempotent replay of the whole batch in a new process: identical results. Opening the ledger is a restart boundary and auto-pauses active v1 first (core invariant).
    let replay = run_apply(&db, OP, &c1); let rj = ok_json(&replay); assert_eq!(rj, j1, "idempotent replay returns identical stored results"); let rs = ok_json(&run_read(&db, OP, "status", &[])); assert_eq!(rs["states"][0]["status"], json!("paused")); assert_eq!(rs["states"][0]["status_reason"], json!("restart_recovery")); assert_eq!(rs["states"][0]["revision"].as_u64(), Some(5)); assert_eq!(rs["states"][0]["epoch"].as_u64(), Some(4)); assert_eq!(rs["ledger"]["commands"].as_u64(), Some(4)); assert_eq!(rs["ledger"]["audit_events"].as_u64(), Some(5), "only RestartPause appended, idempotent commands added no audit");
    // Second batch continues from paused(restart_recovery): Resume CAS → operator evidence → exact-all accept → invalidate → resume → abandon → new version proposed → activate.
    let batch2 = vec![
        cmd("c-resume-restart", OP, 5, Some(4), "Resume", json!({"goal_id":GOAL,"version":1})),
        evidence(GOAL,1,"ev-exact_ok",'a',6,5),
        evidence(GOAL,1,"ev-p95",'b',6,5),
        accept_cmd(GOAL,1,"report-cli-1",6,5),
        cmd("c-invalidate", OP, 7, Some(6), "InvalidateAcceptance", json!({"goal_id":GOAL,"version":1,"reason":"operator_reconsideration"})),
        cmd("c-resume-after-inv", OP, 8, Some(7), "Resume", json!({"goal_id":GOAL,"version":1})),
        cmd("c-abandon", OP, 9, Some(8), "Abandon", json!({"goal_id":GOAL,"version":1})),
        cmd("c-create-v2", OP, 10, Some(9), "CreateProposal", serde_json::to_value(def(OP,2,Some(1))).unwrap()),
        cmd("c-activate-v2", OP, 1, Some(10), "Activate", json!({"goal_id":GOAL,"version":2})),
    ];
    write_commands(&c2, &batch2);
    let out2 = run_apply(&db, OP, &c2); let j2 = ok_json(&out2); assert_eq!(j2["processed"].as_u64(), Some(9));
    assert_eq!(j2["results"][1]["result"]["kind"], json!("operator_attestation")); assert_eq!(j2["results"][1]["result"]["trust"], json!("operator_attested")); assert_eq!(j2["results"][1]["result"]["captured_by"], json!(OP));
    assert_eq!(j2["results"][3]["result"]["status"], json!("achieved")); assert_eq!(j2["results"][3]["result"]["standing"], json!(true)); assert!(j2["results"][3]["result"]["acceptance_id"].as_str().unwrap().len() > 1); assert_eq!(j2["results"][3]["result"]["decision_hash"].as_str().unwrap().len(), 64);
    assert_eq!(j2["results"][4]["result"]["status"], json!("paused")); assert_eq!(j2["results"][4]["result"]["reason"], json!("operator_reconsideration")); assert_eq!(j2["results"][7]["result"]["epoch"].as_u64(), Some(10));
    let final_status = run_read(&db, OP, "status", &[]); let fsj = ok_json(&final_status); let states = fsj["states"].as_array().unwrap(); assert_eq!(states.len(), 2); assert_eq!(states[0]["version"].as_u64(), Some(1)); assert_eq!(states[0]["status"], json!("abandoned")); assert_eq!(states[0]["revision"].as_u64(), Some(10)); assert_eq!(states[0]["epoch"].as_u64(), Some(9)); assert_eq!(states[0]["standing"], json!(false)); assert_eq!(states[1]["version"].as_u64(), Some(2)); assert_eq!(states[1]["status"], json!("active")); assert_eq!(states[1]["revision"].as_u64(), Some(2)); assert_eq!(states[1]["epoch"].as_u64(), Some(11)); assert_eq!(states[1]["standing"], json!(false));
    let l = &fsj["ledger"]; assert_eq!(l["goals"].as_u64(), Some(1)); assert_eq!(l["versions"].as_u64(), Some(2)); assert_eq!(l["evidence_records"].as_u64(), Some(2)); assert_eq!(l["manifests"].as_u64(), Some(1)); assert_eq!(l["reports"].as_u64(), Some(1)); assert_eq!(l["acceptances"].as_u64(), Some(1)); assert_eq!(l["invalidations"].as_u64(), Some(1)); assert_eq!(l["state_records"].as_u64(), Some(12)); assert_eq!(l["commands"].as_u64(), Some(13)); assert_eq!(l["audit_events"].as_u64(), Some(14));
    let filtered = ok_json(&run_goals(&["status".into(),"--db".into(),db.to_string_lossy().into_owned(),"--operator".into(),OP.into(),"--goal".into(),GOAL.into()])); assert_eq!(filtered["states"].as_array().unwrap().len(), 2);
    let before_final_read = snap(&db); let vf = run_read(&db, OP, "verify", &[]); assert_eq!(vf.status.code(), Some(0)); assert_eq!(snap(&db), before_final_read, "final read-only verify leaves bytes/hash/len/mtime unchanged");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn goals_cli_supersedes_active_version_and_rejects_cas_idempotence_conflicts_without_fake_success() {
    let root = temp("supersede"); let db = root.join("goals.sqlite");
    let live = root.join("live.json"); let cmds = vec![
        cmd("s-create-v1", OP, 0, Some(0), "CreateProposal", serde_json::to_value(def(OP,1,None)).unwrap()),
        cmd("s-activate-v1", OP, 1, Some(0), "Activate", json!({"goal_id":GOAL,"version":1})),
        cmd("s-create-v2", OP, 2, Some(1), "CreateProposal", serde_json::to_value(def(OP,2,Some(1))).unwrap()),
        cmd("s-activate-v2", OP, 1, Some(2), "Activate", json!({"goal_id":GOAL,"version":2})),
    ];
    write_commands(&live, &cmds); let j = ok_json(&run_apply(&db, OP, &live)); assert_eq!(j["processed"].as_u64(), Some(4)); assert_eq!(j["results"][2]["result"]["epoch"].as_u64(), Some(2)); assert_eq!(j["results"][3]["result"]["goal_id"], json!(GOAL));
    let s = ok_json(&run_read(&db, OP, "status", &[])); let states = s["states"].as_array().unwrap(); assert_eq!(states[0]["status"], json!("superseded")); assert_eq!(states[0]["revision"].as_u64(), Some(3)); assert_eq!(states[0]["epoch"].as_u64(), Some(3)); assert_eq!(states[1]["status"], json!("active")); assert_eq!(states[1]["revision"].as_u64(), Some(2)); assert_eq!(states[1]["epoch"].as_u64(), Some(4));

    let root2 = temp("cas"); let db2 = root2.join("goals.sqlite"); let paused = root2.join("paused.json");
    write_commands(&paused, &[cmd("r-create",OP,0,Some(0),"CreateProposal",serde_json::to_value(def(OP,1,None)).unwrap()),cmd("r-act",OP,1,Some(0),"Activate",json!({"goal_id":GOAL,"version":1})),cmd("r-pause",OP,2,Some(1),"Pause",json!({"goal_id":GOAL,"version":1}))]);
    assert_eq!(ok_json(&run_apply(&db2,OP,&paused))["processed"].as_u64(),Some(3));
    let wrong_rev = root2.join("wrong-rev.json"); write_commands(&wrong_rev,&[cmd("r-resume-wrong-rev",OP,2,Some(2),"Resume",json!({"goal_id":GOAL,"version":1}))]);
    let o = run_apply(&db2,OP,&wrong_rev); assert_eq!(typed_error(&o),"cas_conflict"); assert!(!String::from_utf8_lossy(&o.stderr).contains("goals.sqlite"));
    assert_eq!(ok_json(&run_read(&db2,OP,"status",&[]))["states"][0]["revision"].as_u64(),Some(3),"CAS failure changes no state");
    let wrong_epoch = root2.join("wrong-epoch.json"); write_commands(&wrong_epoch,&[cmd("r-resume-wrong-epoch",OP,3,Some(1),"Resume",json!({"goal_id":GOAL,"version":1}))]);
    let o = run_apply(&db2,OP,&wrong_epoch); assert_eq!(typed_error(&o),"cas_epoch_conflict"); assert_eq!(ok_json(&run_read(&db2,OP,"status",&[]))["states"][0]["epoch"].as_u64(),Some(2));
    let idem = root2.join("idem-conflict.json"); write_commands(&idem,&[cmd("r-create",OP,3,Some(2),"Pause",json!({"goal_id":GOAL,"version":1}))]);
    let o = run_apply(&db2,OP,&idem); assert_eq!(typed_error(&o),"command_id_conflict"); let s = ok_json(&run_read(&db2,OP,"status",&[])); assert_eq!(s["states"][0]["status"],json!("paused")); assert_eq!(s["ledger"]["commands"].as_u64(),Some(3)); assert_eq!(s["ledger"]["audit_events"].as_u64(),Some(3));
    let good = root2.join("good.json"); write_commands(&good,&[cmd("r-resume-good",OP,3,Some(2),"Resume",json!({"goal_id":GOAL,"version":1}))]); assert_eq!(ok_json(&run_apply(&db2,OP,&good))["processed"].as_u64(),Some(1)); let s=ok_json(&run_read(&db2,OP,"status",&[])); assert_eq!(s["states"][0]["status"],json!("active")); assert_eq!(s["states"][0]["revision"].as_u64(),Some(4)); assert_eq!(s["states"][0]["epoch"].as_u64(),Some(3));
    let _=(root,root2);
}

#[test]
fn goals_cli_missing_invalid_operator_recuse_invalid_command_and_corruption_fail_typed_without_path_echo() {
    let root = temp("errors"); let db = root.join("nested/goals.sqlite"); let missing = root.join("missing.json");
    let o = run_read(&db, OP, "verify", &[]); assert_eq!(typed_error(&o),"ledger_missing"); assert!(!db.exists() && !db.parent().unwrap().exists(),"read-only missing verify creates nothing");
    let o = run_read(&db, OP, "status", &[]); assert_eq!(typed_error(&o),"ledger_missing"); assert!(!db.exists());
    let o = run_apply(&db, OP, &missing); assert_eq!(typed_error(&o),"command_file_unreadable"); assert!(!db.exists(),"missing command file must fail before opening/creating ledger");
    let invalid = root.join("invalid.json"); fs::write(&invalid,b"{not-json").unwrap(); let o = run_apply(&db,OP,&invalid); assert_eq!(typed_error(&o),"invalid_command_json"); assert!(!db.exists());
    let unknown_top = root.join("unknown-top.json"); fs::write(&unknown_top, serde_json::to_string(&json!({"record_type":"goal.command.v1","command_id":"u1","actor":OP,"expected_revision":0,"action":"Pause","payload":{"goal_id":GOAL,"version":1},"injected_secret":"BBBBBBBBBBBBBBBB"})).unwrap()).unwrap(); let o=run_apply(&db,OP,&unknown_top); assert_eq!(typed_error(&o),"invalid_command_json"); assert!(!String::from_utf8_lossy(&o.stderr).contains("BBBBBBBBBBBBBBBB")); assert!(!db.exists());
    let mismatch = root.join("actor-mismatch.json"); write_commands(&mismatch,&[cmd("m1","other-operator",0,Some(0),"Pause",json!({"goal_id":GOAL,"version":1}))]); let o=run_apply(&db,OP,&mismatch); assert_eq!(typed_error(&o),"operator_mismatch"); assert!(!db.exists());
    let bind = root.join("bind.json"); write_commands(&bind,&[cmd("b1",OP,0,Some(0),"Bind",json!({"goal_id":GOAL,"version":1}))]); let o=run_apply(&db,OP,&bind); assert_eq!(typed_error(&o),"g1_recuse"); assert!(!db.exists(),"G2 RECUSE commands rejected before opening ledger");
    let mut auto = def(OP,1,None); auto.evaluation.acceptance_policy.auto_accept=true; auto.definition_hash=goal_definition_hash(&auto).unwrap(); let auto_path=root.join("auto.json"); write_commands(&auto_path,&[cmd("a1",OP,0,Some(0),"CreateProposal",serde_json::to_value(&auto).unwrap())]); let o=run_apply(&db,OP,&auto_path); assert_eq!(typed_error(&o),"g1_recuse"); assert!(db.exists(),"apply opened/created empty ledger before core rejected definition; no command recorded"); let st=ok_json(&run_read(&db,OP,"status",&[])); assert_eq!(st["valid"],json!(true)); assert_eq!(st["ledger"]["versions"].as_u64(),Some(0)); assert_eq!(st["ledger"]["commands"].as_u64(),Some(0)); assert_eq!(st["ledger"]["audit_events"].as_u64(),Some(0));
    // invalid arguments: all typed invalid_argument, stdout empty, values not echoed.
    let bad = vec![vec!["verify".to_string(),"--db".into(),db.to_string_lossy().into_owned()],vec!["unknown".to_string()],vec!["apply".into(),"--db".into(),db.to_string_lossy().into_owned(),"--operator".into(),OP.into()],vec!["status".into(),"--db".into(),db.to_string_lossy().into_owned(),"--operator".into(),OP.into(),"--command-file".into(),"x".into()],vec!["verify".into(),"--db".into(),db.to_string_lossy().into_owned(),"--operator".into(),"bad op with spaces".into()]];
    for a in bad { let o=run_goals(&a); assert_eq!(typed_error(&o),"invalid_argument","args={a:?}"); let t=String::from_utf8_lossy(&o.stderr); assert!(!t.contains("goals.sqlite")&&!t.contains("bad op with spaces"),"argument error must not echo values: {t}"); }
    let o = run_goals(&[]); assert_eq!(typed_error(&o),"invalid_argument");
    let help = run_goals(&["--help".into()]); assert_eq!(help.status.code(),Some(0)); let h=String::from_utf8_lossy(&help.stdout); assert!(h.contains("apply")&&h.contains("verify")&&h.contains("status"));
    // Wrong operator on valid empty ledger and non-existent goal are read-only typed errors.
    let valid_db = root.join("valid.sqlite"); let valid_file = root.join("create.json"); write_commands(&valid_file,&[cmd("v1",OP,0,Some(0),"CreateProposal",serde_json::to_value(def(OP,1,None)).unwrap())]); ok_json(&run_apply(&valid_db,OP,&valid_file)); let snaps=snap(&valid_db); let o=run_read(&valid_db,"different-operator","verify",&[]); assert_eq!(typed_error(&o),"operator_mismatch"); let o=run_goals(&["status".into(),"--db".into(),valid_db.to_string_lossy().into_owned(),"--operator".into(),OP.into(),"--goal".into(),"goal:not-there".into()]); assert_eq!(typed_error(&o),"not_found"); assert_eq!(snap(&valid_db),snaps);
    // Tampered audit record: read-only verify/status and mutating apply all fail closed typed; read-only bytes/mtime unchanged.
    let corrupt = root.join("corrupt.sqlite"); let corrupt_file = root.join("corrupt-commands.json"); write_commands(&corrupt_file,&[cmd("k1",OP,0,Some(0),"CreateProposal",serde_json::to_value(def(OP,1,None)).unwrap()),cmd("k2",OP,1,Some(0),"Activate",json!({"goal_id":GOAL,"version":1}))]); ok_json(&run_apply(&corrupt,OP,&corrupt_file));
    let raw=rusqlite::Connection::open(&corrupt).unwrap(); raw.execute_batch("DROP TRIGGER goals_goal_audit_no_UPDATE; UPDATE goal_audit SET event_json=replace(event_json,'CreateProposal','TamperedAction') WHERE seq=1;").unwrap(); drop(raw); let corrupt_before=snap(&corrupt);
    for sub in ["verify","status"] { let o=run_read(&corrupt,OP,sub,&[]); assert_eq!(typed_error(&o),"ledger_verification_failed","corrupt {sub}"); assert_eq!(snap(&corrupt),corrupt_before,"corrupt read-only {sub} must leave bytes unchanged"); }
    let mut_attempt=root.join("corrupt-mutate.json"); write_commands(&mut_attempt,&[cmd("k3",OP,2,Some(1),"Pause",json!({"goal_id":GOAL,"version":1}))]); let o=run_apply(&corrupt,OP,&mut_attempt); assert_eq!(typed_error(&o),"ledger_verification_failed"); assert_eq!(snap(&corrupt),corrupt_before,"corrupt apply fail-closed leaves bytes unchanged");
    for out_stderr in [&o.stderr] { let t=String::from_utf8_lossy(out_stderr); assert!(!t.contains("corrupt.sqlite")&&!t.contains("TamperedAction")); }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn goals_cli_help_and_usage_errors_fail_typed_without_ledger_io() {
    const USAGE: &str = "usage: hr-host goals <subcommand> --db <path> --operator <name> [options]\n  apply  --command-file <strict-json-goal-command-or-array> [--atomic] (default sequential/non-atomic; --atomic all-or-nothing batch)\n  verify (read-only full chain/state/command verification summary)\n  status [--goal <goal-id>] (read-only verification plus latest state metadata)";
    let root = temp("usage-edges");
    let db = root.join("nested/goals.sqlite");
    let db_arg = db.to_string_lossy().into_owned();
    let command_file = root.join("commands.json");
    write_commands(
        &command_file,
        &[cmd(
            "u-create",
            OP,
            0,
            Some(0),
            "CreateProposal",
            serde_json::to_value(def(OP, 1, None)).unwrap(),
        )],
    );
    let command_arg = command_file.to_string_lossy().into_owned();

    // Documented help entry points print exact usage on stdout with exit0 and no ledger I/O.
    let help_cases: &[&[&str]] = &[&["--help"], &["-h"], &["help"], &["verify", "--help"]];
    for raw in help_cases {
        let args: Vec<String> = raw.iter().map(|s| (*s).to_owned()).collect();
        let out = run_goals(&args);
        assert_eq!(
            out.status.code(),
            Some(0),
            "help args={args:?}; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "help stderr must be empty for {args:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim_end(),
            USAGE,
            "help usage for {args:?}"
        );
    }
    assert!(
        !db.exists() && !db.parent().unwrap().exists(),
        "help must not create ledger paths"
    );

    // Documented option/argument refusal edges: typed exit2, empty stdout, no value echo, no ledger I/O.
    let op_129 = "o".repeat(129);
    let bad_args: &[&[&str]] = &[
        &["verify", "--db", db_arg.as_str()],
        &["verify", "--operator", OP],
        &["verify", "--db"],
        &["verify", "--db", db_arg.as_str(), "--operator"],
        &[
            "verify",
            "--db",
            db_arg.as_str(),
            "--operator",
            OP,
            "--db",
            db_arg.as_str(),
        ],
        &[
            "verify",
            "--db",
            db_arg.as_str(),
            "--operator",
            OP,
            "--operator",
            OP,
        ],
        &[
            "verify",
            "--db",
            db_arg.as_str(),
            "--operator",
            OP,
            "--bogus",
        ],
        &[
            "status",
            "--db",
            db_arg.as_str(),
            "--operator",
            OP,
            "--goal",
        ],
        &[
            "status",
            "--db",
            db_arg.as_str(),
            "--operator",
            OP,
            "--goal",
            GOAL,
            "--goal",
            GOAL,
        ],
        &[
            "status",
            "--db",
            db_arg.as_str(),
            "--operator",
            OP,
            "--goal",
            "   ",
        ],
        &[
            "status",
            "--db",
            db_arg.as_str(),
            "--operator",
            OP,
            "--command-file",
            command_arg.as_str(),
        ],
        &["apply", "--db", db_arg.as_str(), "--operator", OP],
        &[
            "apply",
            "--db",
            db_arg.as_str(),
            "--operator",
            OP,
            "--command-file",
        ],
        &[
            "apply",
            "--db",
            db_arg.as_str(),
            "--operator",
            OP,
            "--command-file",
            command_arg.as_str(),
            "--command-file",
            command_arg.as_str(),
        ],
        &[
            "apply",
            "--db",
            db_arg.as_str(),
            "--operator",
            OP,
            "--command-file",
            command_arg.as_str(),
            "--goal",
            GOAL,
        ],
        &[
            "apply",
            "--db",
            db_arg.as_str(),
            "--operator",
            OP,
            "--command-file",
            command_arg.as_str(),
            "--bogus",
        ],
        &["verify", "--db", "   ", "--operator", OP],
        &["verify", "--db", db_arg.as_str(), "--operator", ""],
        &[
            "verify",
            "--db",
            db_arg.as_str(),
            "--operator",
            op_129.as_str(),
        ],
        &["verify", "--db", db_arg.as_str(), "--operator", "bad/op"],
    ];
    for raw in bad_args {
        let args: Vec<String> = raw.iter().map(|s| (*s).to_owned()).collect();
        let out = run_goals(&args);
        assert_eq!(typed_error(&out), "invalid_argument", "args={args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("goals.sqlite")
                && !stderr.contains(db_arg.as_str())
                && !stderr.contains(command_arg.as_str())
                && !stderr.contains(op_129.as_str())
                && !stderr.contains("bad/op"),
            "argument error must not echo values: {stderr}"
        );
    }
    assert!(
        !db.exists() && !db.parent().unwrap().exists(),
        "invalid arguments must not create ledger paths"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn goals_cli_command_envelope_structure_and_recuse_edges_fail_before_ledger_open() {
    const CANARY: &str = "PHASE122-CMD-CANARY-DO-NOT-ECHO";
    let root = temp("cmd-edges");
    let db = root.join("nested/goals.sqlite");
    let single = serde_json::to_string(&cmd(
        "u-pause",
        OP,
        0,
        Some(0),
        "Pause",
        json!({"goal_id": GOAL, "version": 1}),
    ))
    .unwrap();
    let oversized = format!("[{}]", [single.as_str(); 65].join(","));
    let cases: [(&str, String); 10] = [
        ("empty-array", "[]".into()),
        ("scalar-json", "42".into()),
        ("string-json", format!("\"{CANARY}\"")),
        ("oversized-array", oversized),
        (
            "missing-envelope-fields",
            serde_json::to_string(&json!({
                "record_type": "goal.command.v1",
                "command_id": "u1",
                "canary": CANARY
            }))
            .unwrap(),
        ),
        (
            "wrong-record-type",
            serde_json::to_string(&json!({
                "record_type": "goal.command.v2",
                "command_id": "u1",
                "actor": OP,
                "expected_revision": 0,
                "action": "Pause",
                "payload": {"goal_id": GOAL, "version": 1, "canary": CANARY}
            }))
            .unwrap(),
        ),
        (
            "bad-command-id-empty",
            serde_json::to_string(&cmd(
                "",
                OP,
                0,
                Some(0),
                "Pause",
                json!({"goal_id": GOAL, "version": 1}),
            ))
            .unwrap(),
        ),
        (
            "bad-command-id-chars",
            serde_json::to_string(&cmd(
                "bad id",
                OP,
                0,
                Some(0),
                "Pause",
                json!({"goal_id": GOAL, "version": 1}),
            ))
            .unwrap(),
        ),
        (
            "bad-command-id-too-long",
            serde_json::to_string(&cmd(
                &"c".repeat(129),
                OP,
                0,
                Some(0),
                "Pause",
                json!({"goal_id": GOAL, "version": 1}),
            ))
            .unwrap(),
        ),
        (
            "unknown-action",
            serde_json::to_string(&cmd(
                "u-action",
                OP,
                0,
                Some(0),
                "Launch",
                json!({"goal_id": GOAL, "version": 1, "canary": CANARY}),
            ))
            .unwrap(),
        ),
    ];
    for (name, body) in &cases {
        let path = root.join(format!("{name}.json"));
        fs::write(&path, body).unwrap();
        let out = run_apply(&db, OP, &path);
        assert_eq!(typed_error(&out), "invalid_command_json", "case={name}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        let path_text = path.to_string_lossy();
        assert!(
            !stderr.contains(CANARY)
                && !stderr.contains("goals.sqlite")
                && !stderr.contains(path_text.as_ref()),
            "case={name} must not echo raw/path values: {stderr}"
        );
        assert!(
            !db.exists(),
            "case={name} must fail before opening/creating the ledger"
        );
    }

    // All documented G2 recuse actions are typed g1_recuse before ledger open even after a valid command in the same batch.
    for action in [
        "Bind",
        "Unbind",
        "BeginIteration",
        "EndIteration",
        "RevokeAuthority",
    ] {
        let path = root.join(format!("recuse-{action}.json"));
        write_commands(
            &path,
            &[
                cmd(
                    &format!("u-{action}-valid-first"),
                    OP,
                    0,
                    Some(0),
                    "Pause",
                    json!({"goal_id": GOAL, "version": 1}),
                ),
                cmd(
                    &format!("u-{action}-recuse"),
                    OP,
                    0,
                    Some(0),
                    action,
                    json!({"goal_id": GOAL, "version": 1, "canary": CANARY}),
                ),
            ],
        );
        let out = run_apply(&db, OP, &path);
        assert_eq!(typed_error(&out), "g1_recuse", "action={action}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains(CANARY) && !stderr.contains("goals.sqlite"),
            "action={action} must not echo values: {stderr}"
        );
        assert!(
            !db.exists(),
            "action={action} must reject before opening/creating the ledger"
        );
    }

    // A valid command followed by an invalid actor/action is rejected before opening the ledger.
    let mixed = [
        (
            "bad-actor-later",
            cmd(
                "u-bad-actor",
                "other-operator",
                0,
                Some(0),
                "Pause",
                json!({"goal_id": GOAL, "version": 1}),
            ),
            "operator_mismatch",
        ),
        (
            "unknown-action-later",
            cmd(
                "u-bad-action",
                OP,
                0,
                Some(0),
                "Launch",
                json!({"goal_id": GOAL, "version": 1}),
            ),
            "invalid_command_json",
        ),
    ];
    for (name, bad, expected_code) in mixed {
        let path = root.join(format!("{name}.json"));
        write_commands(
            &path,
            &[
                cmd(
                    &format!("u-{name}-valid-first"),
                    OP,
                    0,
                    Some(0),
                    "Pause",
                    json!({"goal_id": GOAL, "version": 1}),
                ),
                bad,
            ],
        );
        let out = run_apply(&db, OP, &path);
        assert_eq!(typed_error(&out), expected_code, "mixed={name}");
        assert!(
            !db.exists(),
            "mixed={name} must reject before opening/creating the ledger"
        );
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn goals_cli_refuses_apply_while_another_writer_holds_the_path_lock_without_mutating() {
    let root = temp("lock-busy");
    let db = root.join("goals.sqlite");
    let db_text = db.to_string_lossy().into_owned();
    let create_path = root.join("create.json");
    write_commands(
        &create_path,
        &[cmd(
            "l-create",
            OP,
            0,
            Some(0),
            "CreateProposal",
            serde_json::to_value(def(OP, 1, None)).unwrap(),
        )],
    );
    assert_eq!(
        ok_json(&run_apply(&db, OP, &create_path))["processed"].as_u64(),
        Some(1)
    );
    let next_path = root.join("activate.json");
    write_commands(
        &next_path,
        &[cmd(
            "l-activate",
            OP,
            1,
            Some(0),
            "Activate",
            json!({"goal_id": GOAL, "version": 1}),
        )],
    );

    let hold = GoalLedger::open(&db, OP).expect("another writer holds the per-path lock");
    let held = snap(&db);
    let out = run_apply(&db, OP, &next_path);
    assert_eq!(typed_error(&out), "ledger_busy");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("goal ledger is already owned by another writer or could not be locked"),
        "{stderr}"
    );
    assert!(
        !stderr.contains(&db_text) && !stderr.contains("goals.sqlite"),
        "lock refusal must not echo the database or lock path: {stderr}"
    );
    assert_eq!(snap(&db), held, "lock refusal must not change the ledger");
    drop(hold);

    let applied = ok_json(&run_apply(&db, OP, &next_path));
    assert_eq!(applied["processed"].as_u64(), Some(1));
    assert_eq!(applied["results"][0]["result"]["goal_id"], json!(GOAL));
    let after = ok_json(&run_read(&db, OP, "status", &[]));
    assert_eq!(after["states"][0]["status"], json!("active"));
    assert_eq!(after["states"][0]["revision"].as_u64(), Some(2));
    assert_eq!(after["states"][0]["epoch"].as_u64(), Some(1));
    assert_eq!(after["ledger"]["commands"].as_u64(), Some(2));
    assert_eq!(after["ledger"]["audit_events"].as_u64(), Some(2));
    let _ = fs::remove_dir_all(&root);
}
