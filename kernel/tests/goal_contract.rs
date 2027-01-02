//! PHASE52 G1 operator-only offline Goals frozen CJ1/adversarial contract tests.
use hyperreactor_kernel::host::goals::{canonical::{canonicalize_json,hash_json,hash_value}, *};
use hyperreactor_kernel::host::goals::ledger::{
    inspect_goal_ledger_read_only, read_goal_states_read_only,
};
use serde_json::{json,Value};
use std::path::PathBuf;
const NOW:u64=1_000_000;
fn def(operator:&str,version:u64,parent:Option<u64>)->GoalDefinition{
 let plan=EvaluationPlan{plan_id:"plan-operator-1".into(),plan_version:1,evaluator:EvaluatorRef::Operator,criteria:vec![
  Criterion{id:"exact_ok".into(),statement:"operator attests exact acceptance".into(),required:true,rule:Rule::Exact{expected:true},evidence_requirements:EvidenceRequirements{min_refs:1,allowed_kinds:vec!["operator_attestation".into()],allowed_trust:vec!["operator_attested".into()],max_age_us:None,independent_of_candidate:false}},
  Criterion{id:"p95".into(),statement:"operator attests p95 latency".into(),required:true,rule:Rule::Threshold{metric:"p95_ms".into(),op:"<=".into(),value:100},evidence_requirements:EvidenceRequirements{min_refs:1,allowed_kinds:vec!["operator_attestation".into()],allowed_trust:vec!["operator_attested".into()],max_age_us:None,independent_of_candidate:false}}],
  acceptance_policy:AcceptancePolicy{mode:"operator_only".into(),auto_accept:false,authorized_acceptors:vec![operator.into()],require_all_required:true,require_single_report:true,max_report_age_us:None},protected_refs:None,plan_hash:String::new()};
 let plan=seal_plan(plan).expect("valid frozen operator plan");
 let d=GoalDefinition{record_type:GOAL_DEFINITION.into(),goal_id:"goal:phase52-demo".into(),version,parent_version:parent,lineage:Lineage{parent_goal_id:None},created_at_us:NOW,created_by:operator.into(),origin:Origin{kind:"operator".into(),actor:operator.into(),ref_:None},owner:operator.into(),scope:Scope{namespace:"local".into(),entries:vec![]},objective:Objective{statement:"operator attested offline goal".into(),deliverables:vec![Deliverable{id:"d1".into(),description:"deliverable".into(),required:true}],non_goals:None},evaluation:plan,budget:GoalBudget{max_iterations:1,max_active_wall_ms:1000,max_tokens:1,max_cost_micros:None,max_attempts_per_iteration:1,max_concurrent_bindings:1,max_no_progress_iterations:1},stop_conditions:Some(vec![]),definition_hash:String::new()};
 seal_definition(d).expect("valid sealed definition")
}
fn cmd(id:&str,actor:&str,rev:u64,epoch:Option<u64>,action:&str,payload:Value)->GoalCommandEnvelope{GoalCommandEnvelope{record_type:GOAL_COMMAND.into(),command_id:id.into(),actor:actor.into(),expected_revision:rev,expected_epoch:epoch,action:action.into(),payload}}
fn create(ledger:&mut GoalLedger,d:GoalDefinition)->Value{ledger.apply(&cmd("c-create","operator",0,Some(0),"CreateProposal",serde_json::to_value(&d).unwrap()),NOW).expect("create proposal")}
fn temp(tag:&str)->PathBuf{let p=std::env::temp_dir().join(format!("hr-phase52-{tag}-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));let _=std::fs::remove_dir_all(&p);p}
fn evidence_payload(goal:&str,version:u64,id:&str,subject_byte:char)->Value{json!({"goal_id":goal,"version":version,"evidence_id":id,"subject_hash":subject_byte.to_string().repeat(64),"locator":{"kind":"host_ledger","id":format!("operator-note-{id}")}})}
fn evidence_result(id:&str,metric:&str,observed:i64)->Value{json!({"criterion_id":id,"outcome":"pass","observed_int":observed,"metric":metric,"proof_refs":[format!("ev-{id}")]})}

#[test] fn frozen_cj1_vectors_and_rejects_exact(){
 let fixture:Value=serde_json::from_str(include_str!("fixtures/goals_cj1_vectors.rs")).unwrap();let vectors=fixture["vectors"].as_array().unwrap();assert!(vectors.len()>=8);for v in vectors{let id=v["id"].as_str().unwrap();let raw=serde_json::to_string(&v["value"]).unwrap();let got=canonicalize_json(&raw).unwrap_or_else(|e|panic!("vector {id}: {e}"));assert_eq!(got,v["canonical_utf8"].as_str().unwrap(),"canonical bytes {id}");for d in v["sha256_by_domain"].as_array().unwrap(){let dom=d["domain"].as_str().unwrap();assert_eq!(hash_json(dom,&raw).unwrap(),d["hash"].as_str().unwrap(),"domain hash {id}/{dom}");} }let rejects=fixture["reject_cases"].as_array().unwrap();assert_eq!(rejects.len(),7);for r in rejects{let name=r["name"].as_str().unwrap();let raw=r["raw_json"].as_str().unwrap();if name=="unknown_field"{assert!(serde_json::from_str::<EvaluationReport>(raw).is_err(),"schema rejects self-reported fields");}else{assert!(canonicalize_json(raw).is_err(),"reject case {name} must fail strict CJ1: {raw}");}}
 // Typed canonical hash uses same domain-separated canonical bytes, ignores own *_hash field.
 let d=def("operator",1,None);let v=serde_json::to_value(&d).unwrap();let mut unsigned=v.clone();unsigned.as_object_mut().unwrap().remove("definition_hash");let expected=hyperreactor_kernel::host::goals::canonical::hash_value(GOAL_DEFINITION,&unsigned).unwrap();assert_eq!(d.definition_hash,expected);assert_eq!(d.evaluation.plan_hash,evaluation_plan_hash(&d.evaluation).unwrap());
}

#[test] fn operator_authenticated_exact_acceptance_invalidation_resume_and_derived_standing(){
 let path=temp("lifecycle").join("goals.sqlite");let mut ledger=GoalLedger::open(&path,"operator").expect("open failed");assert_eq!(ledger.operator(),"operator");let d=def("operator",1,None);
 // non-operator command refused before any mutation
 let bad=cmd("c-bad","model",0,Some(0),"CreateProposal",serde_json::to_value(&d).unwrap());assert!(ledger.apply(&bad,NOW).unwrap_err().contains("operator authentication required"));assert_eq!(ledger.audit_events().unwrap().len(),0);
 let create1_res=create(&mut ledger,d);let st=ledger.state("goal:phase52-demo",1).unwrap().unwrap();assert_eq!(create1_res["result"]["epoch"],st.epoch);assert_eq!((st.status,st.revision,st.epoch,st.standing),(GoalStatus::Proposed,1,0,false));assert_eq!(create_dedupe_check(&ledger),true);
 // Activate (CAS)
 let act=cmd("c-act","operator",1,Some(0),"Activate",json!({"goal_id":"goal:phase52-demo","version":1}));let r=ledger.apply(&act,NOW).unwrap();assert_eq!(r["result"]["goal_id"],"goal:phase52-demo");assert_eq!(ledger.state("goal:phase52-demo",1).unwrap().unwrap().status,GoalStatus::Active);assert_eq!(ledger.state("goal:phase52-demo",1).unwrap().unwrap().epoch,1);
 // Stale CAS and wrong epoch must not change state/audit.
 let n_audit=ledger.audit_events().unwrap().len();let stale=cmd("c-stale","operator",1,Some(1),"Pause",json!({"goal_id":"goal:phase52-demo","version":1}));assert!(ledger.apply(&stale,NOW).unwrap_err().contains("CAS conflict"));let wrong_epoch=cmd("c-epoch","operator",2,Some(0),"Pause",json!({"goal_id":"goal:phase52-demo","version":1}));assert!(ledger.apply(&wrong_epoch,NOW).unwrap_err().contains("CAS epoch conflict"));assert_eq!(ledger.audit_events().unwrap().len(),n_audit);assert_eq!(ledger.state("goal:phase52-demo",1).unwrap().unwrap().status,GoalStatus::Active);
 // Same command_id same request -> identical response with no extra state/audit; reused different request -> conflict.
 let r2=ledger.apply(&act,NOW+1).unwrap();assert_eq!(r2,r);assert_eq!(ledger.audit_events().unwrap().len(),n_audit);assert_eq!(ledger.state("goal:phase52-demo",1).unwrap().unwrap().revision,2);
 let collide=cmd("c-act","operator",2,Some(1),"Pause",json!({"goal_id":"goal:phase52-demo","version":1}));assert!(ledger.apply(&collide,NOW).unwrap_err().contains("conflict"));assert_eq!(ledger.state("goal:phase52-demo",1).unwrap().unwrap().revision,2);
 // Operator-attested evidence (recorded by ledger authority, never caller identity/time).
 for (id,byte) in [("ev-exact_ok",'a'),("ev-p95",'b')]{let p=evidence_payload("goal:phase52-demo",1,id,byte);let rec=ledger.apply(&cmd(&format!("c-{id}"),"operator",2,Some(1),"RecordOperatorEvidence",p),NOW).unwrap();assert_eq!(rec["result"]["kind"],"operator_attestation");assert_eq!(rec["result"]["trust"],"operator_attested");assert_eq!(rec["result"]["captured_by"],"operator");let ev=ledger.evidence_record(id).unwrap().unwrap();assert_eq!(ev.captured_by,"operator");assert_eq!(ev.produced_at_us,NOW);assert_eq!(ev.resolved_at_us,NOW);assert_eq!(ev.resolver_version,"host-evidence-resolver/1");assert!(ev.attestation_ref.as_deref().unwrap().starts_with("audit:"));assert_eq!(ev.record_hash,ev.hash().unwrap());}
 // Incomplete/wrong-threshold accepts rejected without new acceptance or revision change.
 let base_results=vec![evidence_result("exact_ok","",80),evidence_result("p95","p95_ms",80)];
 let mut one=base_results.clone();one.truncate(1);let revision=ledger.state("goal:phase52-demo",1).unwrap().unwrap().revision;let bad_accept=cmd("c-bad-accept","operator",revision,Some(1),"Accept",json!({"goal_id":"goal:phase52-demo","version":1,"report_id":"report-bad-1","evidence_ids":["ev-exact_ok","ev-p95"],"results":one}));assert!(ledger.apply(&bad_accept,NOW).unwrap_err().contains("exact-all-criteria"));let mut wrong=base_results.clone();wrong[1]["observed_int"]=json!(120);let bad_threshold=cmd("c-bad-threshold","operator",revision,Some(1),"Accept",json!({"goal_id":"goal:phase52-demo","version":1,"report_id":"report-bad-2","evidence_ids":["ev-exact_ok","ev-p95"],"results":wrong}));assert!(ledger.apply(&bad_threshold,NOW).unwrap_err().contains("threshold not satisfied"));assert_eq!(ledger.state("goal:phase52-demo",1).unwrap().unwrap().status,GoalStatus::Active);assert!(ledger.report("report-bad-1").unwrap().is_none()&&ledger.report("report-bad-2").unwrap().is_none());
 // Exact all-criteria operator acceptance.
 let accept=cmd("c-accept","operator",revision,Some(1),"Accept",json!({"goal_id":"goal:phase52-demo","version":1,"report_id":"report-1","evidence_ids":["ev-exact_ok","ev-p95"],"results":base_results}));let accepted=ledger.apply(&accept,NOW+10).unwrap();let acc_id=accepted["result"]["acceptance_id"].as_str().unwrap().to_owned();let st=ledger.state("goal:phase52-demo",1).unwrap().unwrap();assert_eq!((st.status,st.revision,st.standing.clone()),(GoalStatus::Achieved,3,true));assert!(ledger.standing("goal:phase52-demo",1).unwrap());assert!(ledger.acceptance_is_valid("goal:phase52-demo",1,&acc_id).unwrap());let rep=ledger.report("report-1").unwrap().unwrap();assert_eq!(rep.overall,"pass");assert!(matches!(rep.authority,ReportAuthority::OperatorAttested{..}));let man=ledger.manifest(accepted["result"]["manifest_id"].as_str().unwrap()).unwrap().unwrap();assert_eq!(man.manifest_hash,rep.manifest_hash);assert_eq!(man.items.len(),2);let decision=ledger.acceptance(&acc_id).unwrap().unwrap();assert_eq!(decision.decision,"accept");assert_eq!(decision.authority.actor,"operator");assert_eq!(decision.report_hash,rep.report_hash);assert_eq!(decision.evidence_manifest_hash,man.manifest_hash);
 // Acceptance idempotent retry; no duplicate revision/audit.
 let n=ledger.audit_events().unwrap().len();assert_eq!(ledger.apply(&accept,NOW+11).unwrap(),accepted);assert_eq!(ledger.audit_events().unwrap().len(),n);
 // Invalidation is append-only; standing derived false; old acceptance remains immutable but invalid.
 let inv=cmd("c-invalidate","operator",3,Some(2),"InvalidateAcceptance",json!({"goal_id":"goal:phase52-demo","version":1,"reason":"operator_reconsideration"}));let invres=ledger.apply(&inv,NOW+20).unwrap();assert_eq!(invres["result"]["reason"],"operator_reconsideration");let st=ledger.state("goal:phase52-demo",1).unwrap().unwrap();assert_eq!((st.status,st.revision,st.epoch), (GoalStatus::Paused,4,3));assert_eq!(st.status_reason.as_deref(),Some("acceptance_invalidated:operator_reconsideration"));assert!(!st.standing&&!ledger.standing("goal:phase52-demo",1).unwrap());assert!(!ledger.acceptance_is_valid("goal:phase52-demo",1,&acc_id).unwrap());assert_eq!(ledger.acceptance(&acc_id).unwrap().unwrap(),decision,"acceptance row never mutated");assert_eq!(ledger.invalidations(&acc_id).unwrap().len(),1);let invrec=ledger.invalidations(&acc_id).unwrap().remove(0);assert_eq!(invrec.acceptance_hash,decision.decision_hash);assert_eq!(invrec.invalidation_hash,invrec.hash().unwrap());
 // Resume from acceptance_invalidated allowed, epoch advances; old report cannot be reaccepted.
 let resume=cmd("c-resume","operator",4,Some(3),"Resume",json!({"goal_id":"goal:phase52-demo","version":1}));ledger.apply(&resume,NOW+21).unwrap();let st=ledger.state("goal:phase52-demo",1).unwrap().unwrap();assert_eq!((st.status,st.revision,st.epoch,st.standing),(GoalStatus::Active,5,4,false));let reaccept=cmd("c-reaccept-old","operator",5,Some(4),"Accept",json!({"goal_id":"goal:phase52-demo","version":1,"report_id":"report-1","evidence_ids":["ev-exact_ok","ev-p95"],"results":base_results2()}));assert!(ledger.apply(&reaccept,NOW+22).unwrap_err().contains("report_id already exists"));
 // Fresh report after resume can be accepted; evaluator_trust_revoked invalidation cannot resume same version.
 let accept2=cmd("c-accept2","operator",5,Some(4),"Accept",json!({"goal_id":"goal:phase52-demo","version":1,"report_id":"report-2","evidence_ids":["ev-exact_ok","ev-p95"],"results":base_results2()}));assert!(ledger.apply(&accept2,NOW+23).is_ok());assert_eq!(ledger.state("goal:phase52-demo",1).unwrap().unwrap().status,GoalStatus::Achieved);let inv_trust=cmd("c-invalidate-trust","operator",6,Some(5),"InvalidateAcceptance",json!({"goal_id":"goal:phase52-demo","version":1,"reason":"evaluator_trust_revoked"}));assert!(ledger.apply(&inv_trust,NOW+24).is_ok());assert_eq!(ledger.state("goal:phase52-demo",1).unwrap().unwrap().status_reason.as_deref(),Some("acceptance_invalidated:evaluator_trust_revoked"));let resume_blocked=cmd("c-resume-trust","operator",7,Some(6),"Resume",json!({"goal_id":"goal:phase52-demo","version":1}));assert!(ledger.apply(&resume_blocked,NOW+25).unwrap_err().contains("Resume refused"));assert_eq!(ledger.state("goal:phase52-demo",1).unwrap().unwrap().status,GoalStatus::Paused);drop(ledger);let _=std::fs::remove_dir_all(path.parent().unwrap());
}
fn base_results2()->Vec<Value>{base_results_public()}
fn base_results_public()->Vec<Value>{vec![evidence_result("exact_ok","",80),evidence_result("p95","p95_ms",80)]}
fn create_dedupe_check(ledger:&GoalLedger)->bool{ledger.audit_events().unwrap().len()==1&&ledger.state("goal:phase52-demo",1).unwrap().unwrap().status==GoalStatus::Proposed}

#[test] fn pause_resume_restart_pause_supersede_new_version_and_reject_unsupported_g2(){
 let root=temp("restart");let path=root.join("goals.sqlite");let mut ledger=GoalLedger::open(&path,"operator").unwrap();let create1_res=create(&mut ledger,def("operator",1,None));assert_eq!(create1_res["result"]["epoch"],0);assert_eq!(create1_res["result"]["epoch"].as_u64(),Some(ledger.state("goal:phase52-demo",1).unwrap().unwrap().epoch));assert!(ledger.apply(&cmd("c-act1","operator",1,Some(0),"Activate",json!({"goal_id":"goal:phase52-demo","version":1})),NOW).is_ok());
 let pause=cmd("c-pause","operator",2,Some(1),"Pause",json!({"goal_id":"goal:phase52-demo","version":1}));assert!(ledger.apply(&pause,NOW).is_ok());assert_eq!(ledger.state("goal:phase52-demo",1).unwrap().unwrap().status_reason.as_deref(),Some("operator_pause"));let resume=cmd("c-resume","operator",3,Some(2),"Resume",json!({"goal_id":"goal:phase52-demo","version":1}));assert!(ledger.apply(&resume,NOW).is_ok());assert_eq!(ledger.state("goal:phase52-demo",1).unwrap().unwrap().epoch,3);
 // G2/unsupported action surfaces are RECUSE and do not append audit.
 let n=ledger.audit_events().unwrap().len();let bind=cmd("c-bind","operator",4,Some(3),"Bind",json!({"goal_id":"goal:phase52-demo","version":1}));assert!(ledger.apply(&bind,NOW).unwrap_err().contains("G1 RECUSE"));let begin=cmd("c-iter","operator",4,Some(3),"BeginIteration",json!({}));assert!(ledger.apply(&begin,NOW).unwrap_err().contains("G1 RECUSE"));assert_eq!(ledger.audit_events().unwrap().len(),n);
 // Restart: active => paused(restart_recovery) on open with epoch/revision advance and chained audit.
 assert!(ledger.apply(&cmd("c-act2","operator",4,Some(3),"Activate",json!({"goal_id":"goal:phase52-demo","version":1})),NOW).is_err(),"not proposed");
 let status_before=ledger.state("goal:phase52-demo",1).unwrap().unwrap();assert_eq!((status_before.status,status_before.revision,status_before.epoch),(GoalStatus::Active,4,3));let audit_before=ledger.audit_events().unwrap().len();drop(ledger);
 // second writer while owned impossible already dropped; reopen auto-pauses
 let mut ledger=GoalLedger::open(&path,"operator").unwrap();let st=ledger.state("goal:phase52-demo",1).unwrap().unwrap();assert_eq!((st.status,st.revision,st.epoch),(GoalStatus::Paused,5,4));assert_eq!(st.status_reason.as_deref(),Some("restart_recovery"));assert_eq!(ledger.audit_events().unwrap().len(),audit_before+1);assert_eq!(ledger.audit_events().unwrap().last().unwrap().action,"RestartPause");
 let hold=GoalLedger::open(&path,"operator");assert!(hold.is_err(),"second writable Host must fail while lock held");let resume2=cmd("c-resume-restart","operator",5,Some(4),"Resume",json!({"goal_id":"goal:phase52-demo","version":1}));assert!(ledger.apply(&resume2,NOW).is_ok());assert_eq!(ledger.state("goal:phase52-demo",1).unwrap().unwrap().status,GoalStatus::Active);
 // New version proposal/activation supersedes older active atomically; all new states allocate fresh goal-monotonic epochs.
 let d2=def("operator",2,Some(1));assert!(ledger.apply(&cmd("c-create2","operator",5,Some(3),"CreateProposal",serde_json::to_value(&d2).unwrap()),NOW).is_err(),"stale expected_revision must fail CAS");
 // actual current rev after resume2 =6 epoch5
 assert_eq!((ledger.state("goal:phase52-demo",1).unwrap().unwrap().revision,ledger.state("goal:phase52-demo",1).unwrap().unwrap().epoch),(6,5));let create2_cmd=cmd("c-create2","operator",6,Some(5),"CreateProposal",serde_json::to_value(&d2).unwrap());let create2_res=ledger.apply(&create2_cmd,NOW).unwrap();assert_eq!(create2_res["result"]["epoch"],6,"CreateProposal response must return the allocated fresh epoch");let v2proposal=ledger.state("goal:phase52-demo",2).unwrap().unwrap();assert_eq!((v2proposal.status,v2proposal.revision,v2proposal.epoch),(GoalStatus::Proposed,1,6),"new version proposal epoch is goal-monotonic max+1");assert_eq!(create2_res["result"]["epoch"].as_u64(),Some(v2proposal.epoch),"response epoch equals stored state epoch");let prior_max_epoch=ledger.state_history("goal:phase52-demo",1).unwrap().iter().map(|s|s.epoch).max().unwrap();assert!(v2proposal.epoch>prior_max_epoch);let replay=ledger.apply(&create2_cmd,NOW+1).unwrap();assert_eq!(replay,create2_res,"idempotent CreateProposal replay returns identical response");assert_eq!(replay["result"]["epoch"],6);let returned_epoch=replay["result"]["epoch"].as_u64().expect("returned epoch");assert_eq!(returned_epoch,6);assert!(ledger.apply(&cmd("c-act2","operator",1,Some(returned_epoch),"Activate",json!({"goal_id":"goal:phase52-demo","version":2})),NOW).is_ok(),"Activate with CreateProposal returned epoch must pass CAS");let v1=ledger.state("goal:phase52-demo",1).unwrap().unwrap();let v2=ledger.state("goal:phase52-demo",2).unwrap().unwrap();assert_eq!((v1.status,v1.revision,v1.epoch,v1.standing),(GoalStatus::Superseded,7,7,false),"supersede allocates a fresh goal-monotonic epoch");assert_eq!((v2.status,v2.revision,v2.epoch,v2.standing),(GoalStatus::Active,2,8,false),"new version activation epoch must exceed every prior version epoch");assert!(v2.epoch>v1.epoch&&v1.epoch>v2proposal.epoch&&v2proposal.epoch>prior_max_epoch);let mut es:Vec<u64> = ledger.state_history("goal:phase52-demo",1).unwrap().iter().chain(ledger.state_history("goal:phase52-demo",2).unwrap().iter()).map(|s|s.epoch).collect();let total_epoch_rows=es.len();assert_eq!(total_epoch_rows,9);es.sort_unstable();es.dedup();assert_eq!(es.len(),total_epoch_rows,"every appended state across all goal versions has a unique monotonic epoch (no reuse)");assert_eq!(es,vec![0,1,2,3,4,5,6,7,8]);
 drop(ledger);let _=std::fs::remove_dir_all(&root);
}

#[test] fn unsupported_auto_preauthorized_evaluator_and_tamper_are_failclosed(){
 // auto_accept/preauthorized/evaluator receipts are NOT_IMPLEMENTED and fail semantic validation.
 let d=def("operator",1,None);let mut auto=d.evaluation.clone();auto.acceptance_policy.auto_accept=true;assert!(validate_plan(&auto).unwrap_err().contains("RECUSE"));let mut pre=d.evaluation.clone();pre.acceptance_policy.mode="preauthorized_evaluator".into();assert!(validate_plan(&pre).unwrap_err().contains("RECUSE"));let mut ev=d.evaluation.clone();ev.evaluator=EvaluatorRef::RegisteredIndependentEvaluator{evaluator_id:"x".into(),version:1,adapter_hash:"0".repeat(64)};assert!(validate_plan(&ev).unwrap_err().contains("RECUSE"));
 // G1-2: previously ignored predicates/fields must be explicit G1 RECUSE, not silently unsatisfiable/ignored.
 let mut ex=d.evaluation.clone();ex.criteria[0].rule=Rule::Exact{expected:false};assert!(validate_plan(&ex).unwrap_err().contains("RECUSE"));let mut ind=d.evaluation.clone();ind.criteria[0].evidence_requirements.independent_of_candidate=true;assert!(validate_plan(&ind).unwrap_err().contains("RECUSE"));let mut age=d.evaluation.clone();age.acceptance_policy.max_report_age_us=Some(1);assert!(validate_plan(&age).unwrap_err().contains("RECUSE"));let mut prot=d.evaluation.clone();prot.protected_refs=Some(json!({"baselines":[]}));assert!(validate_plan(&prot).unwrap_err().contains("RECUSE"));let mut cost=d.clone();cost.budget.max_cost_micros=Some(1);assert!(validate_definition(&cost).unwrap_err().contains("RECUSE"));let mut stops=d.clone();stops.stop_conditions=Some(vec![StopCondition::MaxIterations]);assert!(validate_definition(&stops).unwrap_err().contains("RECUSE"));
 let root=temp("tamper");let path=root.join("goals.sqlite");let mut ledger=GoalLedger::open(&path,"operator").unwrap();create(&mut ledger,def("operator",1,None));let before=ledger.audit_events().unwrap().len();drop(ledger);
 // Tamper while no ledger is open: triggers guard normal writes, but an adversary can drop them; hash revalidation must fail-closed.
 let conn=rusqlite::Connection::open(&path).unwrap();conn.execute_batch("DROP TRIGGER goals_goal_audit_no_UPDATE; UPDATE goal_audit SET event_json=replace(event_json,'CreateProposal','TamperedAction') WHERE seq=1;").unwrap();drop(conn);let reopened=GoalLedger::open(&path,"operator");assert!(reopened.is_err(),"tampered audit must fail closed before restart auto-pause");let e=format!("{:?}",reopened.err().unwrap());assert!(e.contains("audit")&&(e.contains("hash")||e.contains("checksum")),"{e}");assert!(!path.with_file_name("goals.sqlite.lock").exists(),"failed open releases process lock");
 // Separate DB: tampered definition JSON with valid DB/audit untouched is caught by definition hash validation.
 let root2=temp("tamper-def");let p2=root2.join("goals.sqlite");let mut l2=GoalLedger::open(&p2,"operator").unwrap();create(&mut l2,def("operator",1,None));drop(l2);let c2=rusqlite::Connection::open(&p2).unwrap();c2.execute_batch("DROP TRIGGER goals_goal_definitions_no_UPDATE; UPDATE goal_definitions SET definition_json=replace(definition_json,'operator attested offline goal','tampered objective text') WHERE version=1;").unwrap();drop(c2);assert!(GoalLedger::open(&p2,"operator").is_err(),"tampered immutable definition must fail closed");let _=(before,root);
}


fn active_with_evidence(tag:&str)->(PathBuf,PathBuf){let root=temp(tag);let path=root.join("goals.sqlite");let mut ledger=GoalLedger::open(&path,"operator").unwrap();create(&mut ledger,def("operator",1,None));assert!(ledger.apply(&cmd("c-act","operator",1,Some(0),"Activate",json!({"goal_id":"goal:phase52-demo","version":1})),NOW).is_ok());assert!(ledger.apply(&cmd("c-ev","operator",2,Some(1),"RecordOperatorEvidence",evidence_payload("goal:phase52-demo",1,"ev-exact_ok",'a')),NOW).is_ok());drop(ledger);(root,path)}

#[test] fn embedded_hash_triples_and_forged_state_command_links_failclosed(){
 // Evidence embedded hash and column both rewritten to a bogus value while computed canonical hash differs.
 let (root,path)=active_with_evidence("tamper-triple");
 let conn=rusqlite::Connection::open(&path).unwrap();let old:String=conn.query_row("SELECT record_hash FROM goal_evidence WHERE evidence_id='ev-exact_ok'",[],|r|r.get(0)).unwrap();let zeros="0".repeat(64);conn.execute_batch("DROP TRIGGER goals_goal_evidence_no_UPDATE;").unwrap();let changed=conn.execute("UPDATE goal_evidence SET record_json=replace(record_json,?1,?2),record_hash=?2 WHERE evidence_id='ev-exact_ok'",rusqlite::params![old,zeros]).unwrap();assert_eq!(changed,1);drop(conn);let e=GoalLedger::open(&path,"operator").err().expect("forged evidence hash triple must fail closed");assert!(e.contains("embedded/column/computed hash mismatch"),"{e}");
 // Evidence column mismatch while embedded hash remains original.
 let (root2,path2)=active_with_evidence("tamper-col");
 let c2=rusqlite::Connection::open(&path2).unwrap();c2.execute_batch("DROP TRIGGER goals_goal_evidence_no_UPDATE;").unwrap();c2.execute("UPDATE goal_evidence SET record_hash=?1 WHERE evidence_id='ev-exact_ok'",[&zeros]).unwrap();drop(c2);assert!(GoalLedger::open(&path2,"operator").is_err(),"embedded != column must fail closed");
 // Direct INSERT forged state (columns and embedded JSON internally consistent) no longer evades audit state bundle.
 let (root3,path3)=active_with_evidence("tamper-state");
 let (gid,ver,rev,ep,reason,updated,audit_seq):(String,i64,i64,i64,String,i64,i64)=("goal:phase52-demo".into(),1,3,2,"operator_pause".into(),NOW as i64,3);
 let forged=GoalStateRecord{record_type:GOAL_STATE.into(),goal_id:gid.clone(),version:1,status:GoalStatus::Paused,revision:3,epoch:ep as u64,standing:false,updated_at_us:updated as u64,status_reason:Some("operator_pause".into()),accepted_acceptance_id:None};let js=serde_json::to_string(&forged).unwrap();
 let c3=rusqlite::Connection::open(&path3).unwrap();c3.execute("INSERT INTO goal_states(goal_id,version,revision,epoch,status,status_reason,accepted_acceptance_id,standing,updated_at_us,audit_seq,record_json) VALUES(?1,?2,?3,?4,?5,?6,NULL,0,?7,?8,?9)",rusqlite::params![gid,ver,rev,ep,"paused",reason,updated,audit_seq,js]).unwrap();drop(c3);let e=GoalLedger::open(&path3,"operator").err().expect("forged state must fail audit bundle");assert!(e.contains("audit state bundle mismatch"),"{e}");
 // Direct INSERT forged command row with syntactically valid request/hash but no audit event is rejected.
 let root4=temp("tamper-cmd");let path4=root4.join("goals.sqlite");let mut l4=GoalLedger::open(&path4,"operator").unwrap();create(&mut l4,def("operator",1,None));drop(l4);let fake=cmd("c-forged","operator",1,Some(0),"Pause",json!({"goal_id":"goal:phase52-demo","version":1}));let rh=hash_value("goal.command_request.v1",&serde_json::to_value(&fake).unwrap()).unwrap();let rj=serde_json::to_string(&fake).unwrap();let c4=rusqlite::Connection::open(&path4).unwrap();c4.execute("INSERT INTO goal_commands(command_id,request_hash,result_json,actor,action,request_json) VALUES(?1,?2,?3,?4,?5,?6)",rusqlite::params!["c-forged",rh,"{\"result\":{\"forged\":true}}","operator","Pause",rj]).unwrap();drop(c4);let e=GoalLedger::open(&path4,"operator").err().expect("forged command must fail audit mapping");assert!(e.contains("does not map to exactly one audit event"),"{e}");
 for r in [root,root2,root3,root4]{let _=std::fs::remove_dir_all(r);}
}

fn accepted_ledger(tag: &str) -> (PathBuf, GoalLedger, String) {
    let root = temp(tag);
    let path = root.join("goals.sqlite");
    let mut ledger = GoalLedger::open(&path, "operator").unwrap();
    create(&mut ledger, def("operator", 1, None));
    assert!(
        ledger
            .apply(
                &cmd(
                    "c-act",
                    "operator",
                    1,
                    Some(0),
                    "Activate",
                    json!({"goal_id": "goal:phase52-demo", "version": 1}),
                ),
                NOW,
            )
            .is_ok()
    );
    for (id, byte) in [("ev-exact_ok", 'a'), ("ev-p95", 'b')] {
        assert!(
            ledger
                .apply(
                    &cmd(
                        &format!("c-ev-{id}"),
                        "operator",
                        2,
                        Some(1),
                        "RecordOperatorEvidence",
                        evidence_payload("goal:phase52-demo", 1, id, byte),
                    ),
                    NOW,
                )
                .is_ok()
        );
    }
    let accepted = ledger
        .apply(
            &cmd(
                "c-accept",
                "operator",
                2,
                Some(1),
                "Accept",
                json!({
                    "goal_id": "goal:phase52-demo",
                    "version": 1,
                    "report_id": "report-inv",
                    "evidence_ids": ["ev-exact_ok", "ev-p95"],
                    "results": base_results2()
                }),
            ),
            NOW,
        )
        .unwrap();
    let acc_id = accepted["result"]["acceptance_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let st = ledger.state("goal:phase52-demo", 1).unwrap().unwrap();
    assert_eq!(
        (st.status, st.revision, st.epoch, st.standing),
        (GoalStatus::Achieved, 3, 2, true)
    );
    (root, ledger, acc_id)
}

#[test]
fn frozen_invalidation_reasons_resume_allowlist_and_unknown_reason_are_failclosed() {
    const GOAL_ID: &str = "goal:phase52-demo";
    let (root, mut ledger, mut acc_id) = accepted_ledger("invalidation-allowlist");

    // Unknown reasons are in the frozen-enum rejection path: no state/audit/acceptance mutation.
    let before_unknown = ledger.state(GOAL_ID, 1).unwrap().unwrap();
    let acceptance_before = ledger.acceptance(&acc_id).unwrap().unwrap();
    let audit_before = ledger.audit_events().unwrap().len();
    let err = ledger
        .apply(
            &cmd(
                "c-inv-unknown",
                "operator",
                before_unknown.revision,
                Some(before_unknown.epoch),
                "InvalidateAcceptance",
                json!({"goal_id": GOAL_ID, "version": 1, "reason": "not_in_frozen_enum"}),
            ),
            NOW,
        )
        .unwrap_err();
    assert!(err.contains("unknown invalidation reason"), "{err}");
    let after_unknown = ledger.state(GOAL_ID, 1).unwrap().unwrap();
    assert_eq!(
        (
            after_unknown.status,
            after_unknown.revision,
            after_unknown.epoch,
            after_unknown.standing
        ),
        (GoalStatus::Achieved, 3, 2, true)
    );
    assert_eq!(
        after_unknown.accepted_acceptance_id.as_deref(),
        Some(acc_id.as_str())
    );
    assert_eq!(ledger.audit_events().unwrap().len(), audit_before);
    assert!(ledger.acceptance_is_valid(GOAL_ID, 1, &acc_id).unwrap());
    assert!(ledger.invalidations(&acc_id).unwrap().is_empty());
    assert_eq!(
        ledger.acceptance(&acc_id).unwrap().unwrap(),
        acceptance_before
    );

    for (index, reason) in [
        "evidence_tampered",
        "evidence_missing",
        "operator_reconsideration",
    ]
    .into_iter()
    .enumerate()
    {
        let before = ledger.state(GOAL_ID, 1).unwrap().unwrap();
        assert_eq!(
            (before.status, before.standing),
            (GoalStatus::Achieved, true)
        );
        let inv = ledger
            .apply(
                &cmd(
                    &format!("c-inv-{reason}"),
                    "operator",
                    before.revision,
                    Some(before.epoch),
                    "InvalidateAcceptance",
                    json!({"goal_id": GOAL_ID, "version": 1, "reason": reason}),
                ),
                NOW,
            )
            .unwrap();
        assert_eq!(inv["result"]["reason"], reason);
        let invalidated = ledger.state(GOAL_ID, 1).unwrap().unwrap();
        assert_eq!(
            (
                invalidated.status,
                invalidated.revision,
                invalidated.epoch,
                invalidated.standing
            ),
            (
                GoalStatus::Paused,
                before.revision + 1,
                before.epoch + 1,
                false
            )
        );
        let expected_reason = format!("acceptance_invalidated:{reason}");
        assert_eq!(
            invalidated.status_reason.as_deref(),
            Some(expected_reason.as_str())
        );
        assert!(!ledger.standing(GOAL_ID, 1).unwrap());
        assert!(!ledger.acceptance_is_valid(GOAL_ID, 1, &acc_id).unwrap());
        assert_eq!(ledger.invalidations(&acc_id).unwrap().len(), 1);
        assert!(
            ledger
                .apply(
                    &cmd(
                        &format!("c-resume-{reason}"),
                        "operator",
                        invalidated.revision,
                        Some(invalidated.epoch),
                        "Resume",
                        json!({"goal_id": GOAL_ID, "version": 1}),
                    ),
                    NOW,
                )
                .is_ok(),
            "resume must be allowed after {reason}"
        );
        let resumed = ledger.state(GOAL_ID, 1).unwrap().unwrap();
        assert_eq!(
            (
                resumed.status,
                resumed.revision,
                resumed.epoch,
                resumed.standing
            ),
            (
                GoalStatus::Active,
                invalidated.revision + 1,
                invalidated.epoch + 1,
                false
            )
        );
        let accepted = ledger
            .apply(
                &cmd(
                    &format!("c-accept-{}", index + 2),
                    "operator",
                    resumed.revision,
                    Some(resumed.epoch),
                    "Accept",
                    json!({
                        "goal_id": GOAL_ID,
                        "version": 1,
                        "report_id": format!("report-inv-{}", index + 2),
                        "evidence_ids": ["ev-exact_ok", "ev-p95"],
                        "results": base_results2()
                    }),
                ),
                NOW,
            )
            .unwrap();
        acc_id = accepted["result"]["acceptance_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let reaccepted = ledger.state(GOAL_ID, 1).unwrap().unwrap();
        assert_eq!(
            (reaccepted.status, reaccepted.standing),
            (GoalStatus::Achieved, true)
        );
        assert!(ledger.acceptance_is_valid(GOAL_ID, 1, &acc_id).unwrap());
    }

    // Evaluator trust revoked cannot resume the same version; failed resume leaves state/audit intact.
    let before = ledger.state(GOAL_ID, 1).unwrap().unwrap();
    let inv = ledger
        .apply(
            &cmd(
                "c-inv-evaluator_trust_revoked",
                "operator",
                before.revision,
                Some(before.epoch),
                "InvalidateAcceptance",
                json!({
                    "goal_id": GOAL_ID,
                    "version": 1,
                    "reason": "evaluator_trust_revoked"
                }),
            ),
            NOW,
        )
        .unwrap();
    assert_eq!(inv["result"]["reason"], "evaluator_trust_revoked");
    let invalidated = ledger.state(GOAL_ID, 1).unwrap().unwrap();
    assert_eq!(
        (invalidated.status, invalidated.standing),
        (GoalStatus::Paused, false)
    );
    let audit_before_resume = ledger.audit_events().unwrap().len();
    let err = ledger
        .apply(
            &cmd(
                "c-resume-evaluator_trust_revoked",
                "operator",
                invalidated.revision,
                Some(invalidated.epoch),
                "Resume",
                json!({"goal_id": GOAL_ID, "version": 1}),
            ),
            NOW,
        )
        .unwrap_err();
    assert!(err.contains("Resume refused"), "{err}");
    let still = ledger.state(GOAL_ID, 1).unwrap().unwrap();
    assert_eq!(
        (
            still.status,
            still.revision,
            still.epoch,
            still.standing,
            still.status_reason.as_deref()
        ),
        (
            GoalStatus::Paused,
            invalidated.revision,
            invalidated.epoch,
            false,
            Some("acceptance_invalidated:evaluator_trust_revoked")
        )
    );
    assert!(!ledger.acceptance_is_valid(GOAL_ID, 1, &acc_id).unwrap());
    assert_eq!(ledger.invalidations(&acc_id).unwrap().len(), 1);
    assert_eq!(ledger.audit_events().unwrap().len(), audit_before_resume);
    drop(ledger);
    let _ = std::fs::remove_dir_all(&root);

    // Evidence-authority revocation is the other terminal same-version invalidation reason.
    let (root2, mut ledger2, acc2) = accepted_ledger("invalidation-authority");
    let before = ledger2.state(GOAL_ID, 1).unwrap().unwrap();
    let inv = ledger2
        .apply(
            &cmd(
                "c-inv-evidence_authority_revoked",
                "operator",
                before.revision,
                Some(before.epoch),
                "InvalidateAcceptance",
                json!({
                    "goal_id": GOAL_ID,
                    "version": 1,
                    "reason": "evidence_authority_revoked"
                }),
            ),
            NOW,
        )
        .unwrap();
    assert_eq!(inv["result"]["reason"], "evidence_authority_revoked");
    let invalidated = ledger2.state(GOAL_ID, 1).unwrap().unwrap();
    assert_eq!(
        (
            invalidated.status,
            invalidated.status_reason.as_deref(),
            invalidated.standing
        ),
        (
            GoalStatus::Paused,
            Some("acceptance_invalidated:evidence_authority_revoked"),
            false
        )
    );
    let audit_before_resume = ledger2.audit_events().unwrap().len();
    let err = ledger2
        .apply(
            &cmd(
                "c-resume-evidence_authority_revoked",
                "operator",
                invalidated.revision,
                Some(invalidated.epoch),
                "Resume",
                json!({"goal_id": GOAL_ID, "version": 1}),
            ),
            NOW,
        )
        .unwrap_err();
    assert!(err.contains("Resume refused"), "{err}");
    assert_eq!(
        ledger2.state(GOAL_ID, 1).unwrap().unwrap().status,
        GoalStatus::Paused
    );
    assert!(!ledger2.acceptance_is_valid(GOAL_ID, 1, &acc2).unwrap());
    assert_eq!(ledger2.invalidations(&acc2).unwrap().len(), 1);
    assert_eq!(ledger2.audit_events().unwrap().len(), audit_before_resume);
    drop(ledger2);
    let _ = std::fs::remove_dir_all(&root2);
}
#[test]
fn abandon_enforces_cas_terminal_state_and_supersession_boundaries() {
    const GOAL_ID: &str = "goal:phase52-demo";
    let root = temp("abandon-terminal");
    let path = root.join("goals.sqlite");
    let mut ledger = GoalLedger::open(&path, "operator").unwrap();
    create(&mut ledger, def("operator", 1, None));
    assert!(
        ledger
            .apply(
                &cmd(
                    "c-activate",
                    "operator",
                    1,
                    Some(0),
                    "Activate",
                    json!({"goal_id": GOAL_ID, "version": 1}),
                ),
                NOW,
            )
            .is_ok()
    );
    let active = ledger.state(GOAL_ID, 1).unwrap().unwrap();
    assert_eq!(
        (active.status, active.revision, active.epoch),
        (GoalStatus::Active, 2, 1)
    );
    let audit_before = ledger.audit_events().unwrap().len();

    // Abandon enforces both CAS fields and leaves state/audit untouched on refusal.
    let stale_revision = ledger
        .apply(
            &cmd(
                "c-abandon-stale-revision",
                "operator",
                1,
                Some(1),
                "Abandon",
                json!({"goal_id": GOAL_ID, "version": 1}),
            ),
            NOW,
        )
        .unwrap_err();
    assert!(stale_revision.contains("CAS conflict"), "{stale_revision}");
    let wrong_epoch = ledger
        .apply(
            &cmd(
                "c-abandon-wrong-epoch",
                "operator",
                2,
                Some(0),
                "Abandon",
                json!({"goal_id": GOAL_ID, "version": 1}),
            ),
            NOW,
        )
        .unwrap_err();
    assert!(wrong_epoch.contains("CAS epoch conflict"), "{wrong_epoch}");
    assert_eq!(ledger.audit_events().unwrap().len(), audit_before);
    assert_eq!(ledger.state(GOAL_ID, 1).unwrap().unwrap(), active);

    // A valid Abandon allocates a fresh goal-monotonic epoch and becomes terminal.
    let abandon = ledger
        .apply(
            &cmd(
                "c-abandon",
                "operator",
                2,
                Some(1),
                "Abandon",
                json!({"goal_id": GOAL_ID, "version": 1}),
            ),
            NOW,
        )
        .unwrap();
    assert_eq!(abandon["result"]["goal_id"], GOAL_ID);
    assert_eq!(abandon["result"]["version"], 1);
    let abandoned = ledger.state(GOAL_ID, 1).unwrap().unwrap();
    assert_eq!(
        (
            abandoned.status,
            abandoned.revision,
            abandoned.epoch,
            abandoned.standing
        ),
        (GoalStatus::Abandoned, 3, 2, false)
    );
    assert_eq!(abandoned.status_reason.as_deref(), Some("operator_abandon"));
    let audit = ledger.audit_events().unwrap();
    assert_eq!(audit.len(), audit_before + 1);
    assert_eq!(audit.last().unwrap().action, "Abandon");
    assert_eq!(audit.last().unwrap().actor, "operator");

    // Terminal constraints: no later lifecycle command may leave abandoned.
    for (command_id, action) in [
        ("c-activate-abandoned", "Activate"),
        ("c-pause-abandoned", "Pause"),
        ("c-resume-abandoned", "Resume"),
        ("c-abandon-again", "Abandon"),
    ] {
        let err = ledger
            .apply(
                &cmd(
                    command_id,
                    "operator",
                    3,
                    Some(2),
                    action,
                    json!({"goal_id": GOAL_ID, "version": 1}),
                ),
                NOW,
            )
            .unwrap_err();
        assert!(err.contains("abandoned"), "{action}: {err}");
    }
    assert_eq!(ledger.state(GOAL_ID, 1).unwrap().unwrap(), abandoned);
    assert_eq!(ledger.audit_events().unwrap().len(), audit_before + 1);

    // A newer version may activate, but it must not rewrite the abandoned history.
    let create_v2 = ledger
        .apply(
            &cmd(
                "c-create-v2",
                "operator",
                3,
                Some(2),
                "CreateProposal",
                serde_json::to_value(def("operator", 2, Some(1))).unwrap(),
            ),
            NOW,
        )
        .unwrap();
    assert_eq!(create_v2["result"]["epoch"], 3);
    assert!(
        ledger
            .apply(
                &cmd(
                    "c-activate-v2",
                    "operator",
                    1,
                    Some(3),
                    "Activate",
                    json!({"goal_id": GOAL_ID, "version": 2}),
                ),
                NOW,
            )
            .is_ok()
    );
    assert_eq!(
        ledger.state(GOAL_ID, 1).unwrap().unwrap().status,
        GoalStatus::Abandoned
    );
    let v2 = ledger.state(GOAL_ID, 2).unwrap().unwrap();
    assert_eq!(
        (v2.status, v2.revision, v2.epoch),
        (GoalStatus::Active, 2, 4)
    );
    drop(ledger);
    let _ = std::fs::remove_dir_all(&root);

    // Achieved is terminal for Abandon as well; standing and acceptance stay valid.
    let (root2, mut ledger2, acc_id) = accepted_ledger("abandon-achieved");
    let before = ledger2.state(GOAL_ID, 1).unwrap().unwrap();
    let audit_before = ledger2.audit_events().unwrap().len();
    let err = ledger2
        .apply(
            &cmd(
                "c-abandon-achieved",
                "operator",
                before.revision,
                Some(before.epoch),
                "Abandon",
                json!({"goal_id": GOAL_ID, "version": 1}),
            ),
            NOW,
        )
        .unwrap_err();
    assert!(err.contains("Abandon not allowed from achieved"), "{err}");
    assert_eq!(ledger2.state(GOAL_ID, 1).unwrap().unwrap(), before);
    assert!(ledger2.standing(GOAL_ID, 1).unwrap());
    assert!(ledger2.acceptance_is_valid(GOAL_ID, 1, &acc_id).unwrap());
    assert_eq!(ledger2.audit_events().unwrap().len(), audit_before);
    drop(ledger2);
    let _ = std::fs::remove_dir_all(&root2);
}

#[test]
fn atomic_batch_size_bounds_are_enforced_before_any_write() {
    const GOAL_ID: &str = "goal:phase52-demo";
    let root = temp("atomic-bounds");
    let path = root.join("goals.sqlite");
    let mut ledger = GoalLedger::open(&path, "operator").unwrap();

    let empty = ledger.apply_atomic_batch(&[], NOW).unwrap_err();
    assert_eq!(empty.failed_index, 0);
    assert!(empty.message.contains("1..=64"), "{}", empty.message);
    assert!(ledger.audit_events().unwrap().is_empty());
    assert!(ledger.state(GOAL_ID, 1).unwrap().is_none());

    let oversized: Vec<_> = (0..65)
        .map(|index| {
            cmd(
                &format!("c-over-{index}"),
                "operator",
                0,
                Some(0),
                "Bind",
                json!({"goal_id": GOAL_ID, "version": 1}),
            )
        })
        .collect();
    let over = ledger.apply_atomic_batch(&oversized, NOW).unwrap_err();
    assert_eq!(over.failed_index, 0);
    assert!(over.message.contains("1..=64"), "{}", over.message);
    assert!(ledger.audit_events().unwrap().is_empty());
    assert!(ledger.state(GOAL_ID, 1).unwrap().is_none());

    let mut within = Vec::with_capacity(64);
    within.push(cmd(
        "c-create",
        "operator",
        0,
        Some(0),
        "CreateProposal",
        serde_json::to_value(def("operator", 1, None)).unwrap(),
    ));
    within.push(cmd(
        "c-act",
        "operator",
        1,
        Some(0),
        "Activate",
        json!({"goal_id": GOAL_ID, "version": 1}),
    ));
    for index in 0..62 {
        let evidence_id = format!("ev-border-{index:02}");
        within.push(cmd(
            &format!("c-ev-{index:02}"),
            "operator",
            2,
            Some(1),
            "RecordOperatorEvidence",
            evidence_payload(GOAL_ID, 1, &evidence_id, 'b'),
        ));
    }
    let results = ledger.apply_atomic_batch(&within, NOW).unwrap();
    assert_eq!(results.len(), 64);
    assert_eq!(results[0]["result"]["status"], "proposed");
    assert_eq!(results[1]["result"]["goal_id"], GOAL_ID);
    assert_eq!(results[63]["result"]["evidence_id"], "ev-border-61");
    let state = ledger.state(GOAL_ID, 1).unwrap().unwrap();
    assert_eq!(
        (state.status, state.revision, state.epoch),
        (GoalStatus::Active, 2, 1)
    );
    let audit = ledger.audit_events().unwrap();
    assert_eq!(audit.len(), 64);
    assert_eq!(audit.last().unwrap().action, "RecordOperatorEvidence");
    drop(ledger);
    let (inspection, states) = read_goal_states_read_only(&path, "operator").unwrap();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0], state);
    assert_eq!(inspection.commands, 64);
    assert_eq!(inspection.audit_events, 64);
    assert_eq!(inspection.evidence_records, 62);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn atomic_batch_commits_full_lifecycle_and_replays_stored_results_across_reopen() {
    const GOAL_ID: &str = "goal:phase52-demo";
    let root = temp("atomic-lifecycle");
    let path = root.join("goals.sqlite");
    let mut ledger = GoalLedger::open(&path, "operator").unwrap();
    let batch = [
        cmd(
            "a-create",
            "operator",
            0,
            Some(0),
            "CreateProposal",
            serde_json::to_value(def("operator", 1, None)).unwrap(),
        ),
        cmd(
            "a-activate",
            "operator",
            1,
            Some(0),
            "Activate",
            json!({"goal_id": GOAL_ID, "version": 1}),
        ),
        cmd(
            "a-ev-exact",
            "operator",
            2,
            Some(1),
            "RecordOperatorEvidence",
            evidence_payload(GOAL_ID, 1, "ev-exact_ok", 'a'),
        ),
        cmd(
            "a-ev-p95",
            "operator",
            2,
            Some(1),
            "RecordOperatorEvidence",
            evidence_payload(GOAL_ID, 1, "ev-p95", 'b'),
        ),
        cmd(
            "a-accept",
            "operator",
            2,
            Some(1),
            "Accept",
            json!({
                "goal_id": GOAL_ID,
                "version": 1,
                "report_id": "report-atomic-1",
                "evidence_ids": ["ev-exact_ok", "ev-p95"],
                "results": base_results_public(),
            }),
        ),
    ];
    let results = ledger.apply_atomic_batch(&batch, NOW).unwrap();
    assert_eq!(results.len(), 5);
    assert_eq!(results[0]["result"]["status"], "proposed");
    assert_eq!(results[1]["result"]["goal_id"], GOAL_ID);
    assert_eq!(results[2]["result"]["evidence_id"], "ev-exact_ok");
    assert_eq!(results[3]["result"]["evidence_id"], "ev-p95");
    assert_eq!(results[4]["result"]["status"], "achieved");
    assert_eq!(results[4]["result"]["standing"], json!(true));
    let achieved = ledger.state(GOAL_ID, 1).unwrap().unwrap();
    assert_eq!(
        (
            achieved.status,
            achieved.revision,
            achieved.epoch,
            achieved.standing
        ),
        (GoalStatus::Achieved, 3, 2, true)
    );
    assert!(ledger.standing(GOAL_ID, 1).unwrap());
    let history = ledger.state_history(GOAL_ID, 1).unwrap();
    assert_eq!(history.len(), 3);
    let audit = serde_json::to_value(ledger.audit_events().unwrap()).unwrap();
    assert_eq!(audit.as_array().unwrap().len(), 5);
    drop(ledger);

    // Achieved state has no active row, so reopen adds no restart pause and replay adds no rows.
    let mut ledger = GoalLedger::open(&path, "operator").unwrap();
    assert_eq!(ledger.state(GOAL_ID, 1).unwrap().unwrap(), achieved);
    let replay = ledger.apply_atomic_batch(&batch, NOW + 7).unwrap();
    assert_eq!(replay, results);
    assert_eq!(ledger.state_history(GOAL_ID, 1).unwrap(), history);
    assert_eq!(
        serde_json::to_value(ledger.audit_events().unwrap()).unwrap(),
        audit
    );

    let mixed = [
        batch[0].clone(),
        cmd(
            "a-invalidate",
            "operator",
            3,
            Some(2),
            "InvalidateAcceptance",
            json!({"goal_id": GOAL_ID, "version": 1, "reason": "operator_reconsideration"}),
        ),
        cmd(
            "a-resume",
            "operator",
            4,
            Some(3),
            "Resume",
            json!({"goal_id": GOAL_ID, "version": 1}),
        ),
    ];
    let mixed_results = ledger.apply_atomic_batch(&mixed, NOW + 8).unwrap();
    assert_eq!(mixed_results.len(), 3);
    assert_eq!(mixed_results[0], results[0]);
    assert_eq!(mixed_results[1]["result"]["status"], "paused");
    assert_eq!(
        mixed_results[1]["result"]["reason"],
        "operator_reconsideration"
    );
    assert_eq!(mixed_results[2]["result"]["goal_id"], GOAL_ID);
    let resumed = ledger.state(GOAL_ID, 1).unwrap().unwrap();
    assert_eq!(
        (
            resumed.status,
            resumed.revision,
            resumed.epoch,
            resumed.standing
        ),
        (GoalStatus::Active, 5, 4, false)
    );
    let audit = ledger.audit_events().unwrap();
    assert_eq!(audit.len(), 7);
    assert_eq!(
        audit
            .iter()
            .filter(|event| event.action == "CreateProposal")
            .count(),
        1
    );
    drop(ledger);
    let inspection = inspect_goal_ledger_read_only(&path, "operator").unwrap();
    assert_eq!(inspection.commands, 7);
    assert_eq!(inspection.audit_events, 7);
    assert_eq!(inspection.state_records, 5);
    assert_eq!(inspection.evidence_records, 2);
    assert_eq!(inspection.reports, 1);
    assert_eq!(inspection.acceptances, 1);
    assert_eq!(inspection.invalidations, 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn atomic_batch_failures_roll_back_new_rows_replayed_conflicts_and_stale_cas() {
    const GOAL_ID: &str = "goal:phase52-demo";
    let (root, mut ledger, acc_id) = accepted_ledger("atomic-rollback");
    let path = root.join("goals.sqlite");
    let transition = [
        cmd(
            "a-invalidate",
            "operator",
            3,
            Some(2),
            "InvalidateAcceptance",
            json!({"goal_id": GOAL_ID, "version": 1, "reason": "operator_reconsideration"}),
        ),
        cmd(
            "a-resume",
            "operator",
            4,
            Some(3),
            "Resume",
            json!({"goal_id": GOAL_ID, "version": 1}),
        ),
    ];
    let transitioned = ledger.apply_atomic_batch(&transition, NOW).unwrap();
    assert_eq!(transitioned.len(), 2);
    assert_eq!(transitioned[0]["result"]["status"], "paused");
    assert_eq!(transitioned[1]["result"]["goal_id"], GOAL_ID);
    assert!(!ledger.acceptance_is_valid(GOAL_ID, 1, &acc_id).unwrap());
    assert_eq!(ledger.invalidations(&acc_id).unwrap().len(), 1);
    let active = ledger.state(GOAL_ID, 1).unwrap().unwrap();
    assert_eq!(
        (
            active.status,
            active.revision,
            active.epoch,
            active.standing
        ),
        (GoalStatus::Active, 5, 4, false)
    );
    let history = ledger.state_history(GOAL_ID, 1).unwrap();
    let audit = serde_json::to_value(ledger.audit_events().unwrap()).unwrap();
    assert_eq!(history.len(), 5);
    assert_eq!(audit.as_array().unwrap().len(), 7);

    let mut wrong_results = base_results_public();
    wrong_results[1]["observed_int"] = json!(120);
    let core_failure = [
        cmd(
            "a-rollback-ev-a",
            "operator",
            5,
            Some(4),
            "RecordOperatorEvidence",
            evidence_payload(GOAL_ID, 1, "ev-atomic-a", 'c'),
        ),
        cmd(
            "a-rollback-ev-b",
            "operator",
            5,
            Some(4),
            "RecordOperatorEvidence",
            evidence_payload(GOAL_ID, 1, "ev-atomic-b", 'd'),
        ),
        cmd(
            "a-rollback-accept",
            "operator",
            5,
            Some(4),
            "Accept",
            json!({
                "goal_id": GOAL_ID,
                "version": 1,
                "report_id": "report-atomic-rollback",
                "evidence_ids": ["ev-exact_ok", "ev-p95"],
                "results": wrong_results,
            }),
        ),
    ];
    let err = ledger.apply_atomic_batch(&core_failure, NOW).unwrap_err();
    assert_eq!(err.failed_index, 2);
    assert!(
        err.message.contains("threshold not satisfied"),
        "{}",
        err.message
    );
    assert!(ledger.evidence_record("ev-atomic-a").unwrap().is_none());
    assert!(ledger.evidence_record("ev-atomic-b").unwrap().is_none());
    assert!(ledger.report("report-atomic-rollback").unwrap().is_none());
    assert_eq!(ledger.state(GOAL_ID, 1).unwrap().unwrap(), active);
    assert_eq!(ledger.state_history(GOAL_ID, 1).unwrap(), history);
    assert_eq!(
        serde_json::to_value(ledger.audit_events().unwrap()).unwrap(),
        audit
    );

    let conflict = [
        cmd(
            "a-rollback-ev-c",
            "operator",
            5,
            Some(4),
            "RecordOperatorEvidence",
            evidence_payload(GOAL_ID, 1, "ev-atomic-c", 'e'),
        ),
        cmd(
            "c-create",
            "operator",
            0,
            Some(0),
            "Activate",
            json!({"goal_id": GOAL_ID, "version": 1}),
        ),
    ];
    let err = ledger.apply_atomic_batch(&conflict, NOW).unwrap_err();
    assert_eq!(err.failed_index, 1);
    assert!(err.message.contains("conflict"), "{}", err.message);
    assert!(ledger.evidence_record("ev-atomic-c").unwrap().is_none());
    assert_eq!(ledger.state(GOAL_ID, 1).unwrap().unwrap(), active);
    assert_eq!(ledger.state_history(GOAL_ID, 1).unwrap(), history);
    assert_eq!(
        serde_json::to_value(ledger.audit_events().unwrap()).unwrap(),
        audit
    );

    let stale_cas = [
        cmd(
            "a-rollback-pause",
            "operator",
            5,
            Some(4),
            "Pause",
            json!({"goal_id": GOAL_ID, "version": 1}),
        ),
        cmd(
            "a-rollback-resume-stale",
            "operator",
            5,
            Some(4),
            "Resume",
            json!({"goal_id": GOAL_ID, "version": 1}),
        ),
    ];
    let err = ledger.apply_atomic_batch(&stale_cas, NOW).unwrap_err();
    assert_eq!(err.failed_index, 1);
    assert!(err.message.contains("CAS conflict"), "{}", err.message);
    assert_eq!(ledger.state(GOAL_ID, 1).unwrap().unwrap(), active);
    assert_eq!(ledger.state_history(GOAL_ID, 1).unwrap(), history);
    assert_eq!(
        serde_json::to_value(ledger.audit_events().unwrap()).unwrap(),
        audit
    );
    drop(ledger);
    let (inspection, states) = read_goal_states_read_only(&path, "operator").unwrap();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0], active);
    assert_eq!(inspection.goals, 1);
    assert_eq!(inspection.versions, 1);
    assert_eq!(inspection.evidence_records, 2);
    assert_eq!(inspection.manifests, 1);
    assert_eq!(inspection.reports, 1);
    assert_eq!(inspection.acceptances, 1);
    assert_eq!(inspection.invalidations, 1);
    assert_eq!(inspection.state_records, 5);
    assert_eq!(inspection.commands, 7);
    assert_eq!(inspection.audit_events, 7);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn atomic_batch_restart_recovery_is_separate_from_failed_batch_rollback() {
    const GOAL_ID: &str = "goal:phase52-demo";
    let root = temp("atomic-restart");
    let path = root.join("goals.sqlite");
    let mut ledger = GoalLedger::open(&path, "operator").unwrap();
    let setup = [
        cmd(
            "r-create",
            "operator",
            0,
            Some(0),
            "CreateProposal",
            serde_json::to_value(def("operator", 1, None)).unwrap(),
        ),
        cmd(
            "r-activate",
            "operator",
            1,
            Some(0),
            "Activate",
            json!({"goal_id": GOAL_ID, "version": 1}),
        ),
    ];
    assert_eq!(ledger.apply_atomic_batch(&setup, NOW).unwrap().len(), 2);
    drop(ledger);

    let mut ledger = GoalLedger::open(&path, "operator").unwrap();
    let paused = ledger.state(GOAL_ID, 1).unwrap().unwrap();
    assert_eq!(
        (paused.status, paused.revision, paused.epoch),
        (GoalStatus::Paused, 3, 2)
    );
    assert_eq!(paused.status_reason.as_deref(), Some("restart_recovery"));
    let history = ledger.state_history(GOAL_ID, 1).unwrap();
    let audit = serde_json::to_value(ledger.audit_events().unwrap()).unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(audit.as_array().unwrap().len(), 3);

    let failing = [
        cmd(
            "r-rollback-ev",
            "operator",
            3,
            Some(2),
            "RecordOperatorEvidence",
            evidence_payload(GOAL_ID, 1, "ev-restart-rollback", 'c'),
        ),
        cmd(
            "r-resume-stale-epoch",
            "operator",
            3,
            Some(1),
            "Resume",
            json!({"goal_id": GOAL_ID, "version": 1}),
        ),
    ];
    let err = ledger.apply_atomic_batch(&failing, NOW).unwrap_err();
    assert_eq!(err.failed_index, 1);
    assert!(
        err.message.contains("CAS epoch conflict"),
        "{}",
        err.message
    );
    assert!(
        ledger
            .evidence_record("ev-restart-rollback")
            .unwrap()
            .is_none()
    );
    assert_eq!(ledger.state(GOAL_ID, 1).unwrap().unwrap(), paused);
    assert_eq!(ledger.state_history(GOAL_ID, 1).unwrap(), history);
    assert_eq!(
        serde_json::to_value(ledger.audit_events().unwrap()).unwrap(),
        audit
    );
    let events = ledger.audit_events().unwrap();
    assert_eq!(events.last().unwrap().action, "RestartPause");
    drop(ledger);

    let (inspection, states) = read_goal_states_read_only(&path, "operator").unwrap();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0], paused);
    assert_eq!(inspection.evidence_records, 0);
    assert_eq!(inspection.commands, 2);
    assert_eq!(inspection.audit_events, 3);
    assert_eq!(inspection.state_records, 3);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn atomic_batch_failed_first_command_on_fresh_path_keeps_verified_empty_schema() {
    const GOAL_ID: &str = "goal:phase52-demo";
    let root = temp("atomic-fresh");
    let path = root.join("goals.sqlite");
    assert!(!path.exists());
    let mut ledger = GoalLedger::open(&path, "operator").unwrap();
    assert!(path.exists());
    let failing = [cmd(
        "f-bind",
        "operator",
        0,
        Some(0),
        "Bind",
        json!({"goal_id": GOAL_ID, "version": 1}),
    )];
    let err = ledger.apply_atomic_batch(&failing, NOW).unwrap_err();
    assert_eq!(err.failed_index, 0);
    assert!(err.message.contains("G1 RECUSE"), "{}", err.message);
    assert!(ledger.audit_events().unwrap().is_empty());
    assert!(ledger.state(GOAL_ID, 1).unwrap().is_none());
    drop(ledger);
    assert!(path.exists());
    let (inspection, states) = read_goal_states_read_only(&path, "operator").unwrap();
    assert!(states.is_empty());
    assert_eq!(inspection.schema_version, 2);
    assert_eq!(inspection.goals, 0);
    assert_eq!(inspection.versions, 0);
    assert_eq!(inspection.evidence_records, 0);
    assert_eq!(inspection.manifests, 0);
    assert_eq!(inspection.reports, 0);
    assert_eq!(inspection.acceptances, 0);
    assert_eq!(inspection.invalidations, 0);
    assert_eq!(inspection.state_records, 0);
    assert_eq!(inspection.commands, 0);
    assert_eq!(inspection.audit_events, 0);
    let _ = std::fs::remove_dir_all(&root);
}
