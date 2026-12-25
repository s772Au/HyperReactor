//! Frozen Goals R2 G1 operator-only record types and semantic validation.
//! Schema structures mirror GOALS-SICSA-SCHEMA-R119-R2.json for G1 paths;
//! G2 auto/preauthorized/evaluator receipt/execution paths are explicitly RECUSE.
use super::canonical::{hash_without_hash_field, hash_value, canonicalize_value};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const GOAL_DEFINITION:&str="goal.definition.v1"; pub const GOAL_EVALUATION_PLAN:&str="goal.evaluation_plan.v1"; pub const GOAL_EVIDENCE_RECORD:&str="goal.evidence_record.v1"; pub const GOAL_EVIDENCE_MANIFEST:&str="goal.evidence_manifest.v1"; pub const GOAL_EVALUATION_REPORT:&str="goal.evaluation_report.v1"; pub const GOAL_ACCEPTANCE_DECISION:&str="goal.acceptance_decision.v1"; pub const GOAL_ACCEPTANCE_INVALIDATION:&str="goal.acceptance_invalidation.v1"; pub const GOAL_STATE:&str="goal.state.v1"; pub const GOAL_COMMAND:&str="goal.command.v1"; pub const GOAL_AUDIT_EVENT:&str="goal.audit_event.v1";
pub fn sha256_hex(s:&str)->bool{s.len()==64&&s.bytes().all(|b|matches!(b,b'0'..=b'9'|b'a'..=b'f'))}
fn good_len(s:&str,min:usize,max:usize)->bool{!s.is_empty()&&s.len()>=min&&s.len()<=max}
fn goal_id(s:&str)->bool{s.starts_with("goal:")&&s.len()>5&&s.len()<=133&&s[5..].bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'.'|b'_'|b':'|b'-'))}
fn criterion_id(s:&str)->bool{!s.is_empty()&&s.len()<=64&&s.bytes().all(|b|b.is_ascii_lowercase()||b.is_ascii_digit()||matches!(b,b'_'|b'-'))}
pub(crate) fn token_ok(s:&str,max:usize)->bool{!s.is_empty()&&s.len()<=max&&!s.chars().any(|c|c.is_control())}

#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct ResourceRef{pub kind:String,pub id:String,#[serde(default,skip_serializing_if="Option::is_none")]pub digest:Option<String>}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct Lineage{pub parent_goal_id:Option<String>}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct Origin{pub kind:String,pub actor:String,#[serde(rename = "ref")]pub ref_:Option<String>}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct Scope{pub namespace:String,pub entries:Vec<ResourceRef>}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct Deliverable{pub id:String,pub description:String,pub required:bool}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct Objective{pub statement:String,pub deliverables:Vec<Deliverable>,#[serde(default,skip_serializing_if="Option::is_none")]pub non_goals:Option<Vec<String>>}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(tag="kind",rename_all="snake_case",deny_unknown_fields)] pub enum Rule{OperatorAttest,Exact{expected:bool},Threshold{metric:String,op:String,value:i64},AllOf{children:Vec<Rule>}}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct EvidenceRequirements{pub min_refs:u64,pub allowed_kinds:Vec<String>,pub allowed_trust:Vec<String>,#[serde(default,skip_serializing_if="Option::is_none")]pub max_age_us:Option<u64>,pub independent_of_candidate:bool}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct Criterion{pub id:String,pub statement:String,pub required:bool,pub rule:Rule,pub evidence_requirements:EvidenceRequirements}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(tag="kind",rename_all="snake_case",deny_unknown_fields)] pub enum EvaluatorRef{Operator,TrustedProgram{program_id:String,version:u64,artifact_hash:String,config_hash:String},RegisteredIndependentEvaluator{evaluator_id:String,version:u64,adapter_hash:String}}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct AcceptancePolicy{pub mode:String,pub auto_accept:bool,pub authorized_acceptors:Vec<String>,pub require_all_required:bool,pub require_single_report:bool,#[serde(default,skip_serializing_if="Option::is_none")]pub max_report_age_us:Option<u64>}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct ProtectedRefs{pub baselines:Option<Vec<EvidenceRef>>,pub holdout_commitment:Option<String>}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct EvaluationPlan{pub plan_id:String,pub plan_version:u64,pub evaluator:EvaluatorRef,pub criteria:Vec<Criterion>,pub acceptance_policy:AcceptancePolicy,#[serde(default,skip_serializing_if="Option::is_none")]pub protected_refs:Option<Value>,#[serde(default)]pub plan_hash:String}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct GoalBudget{pub max_iterations:u64,pub max_active_wall_ms:u64,pub max_tokens:u64,#[serde(default,skip_serializing_if="Option::is_none")]pub max_cost_micros:Option<u64>,pub max_attempts_per_iteration:u64,pub max_concurrent_bindings:u64,pub max_no_progress_iterations:u64}
#[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(rename_all="snake_case")] pub enum StopCondition{OperatorPause,OperatorAbandon,MaxIterations,MaxActiveWall,MaxTokens,MaxCost,MaxNoProgress,AuthorityRevoked,AcceptanceInvalidated,NewVersionActivated,RestartRecovery}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct GoalDefinition{pub record_type:String,pub goal_id:String,pub version:u64,pub parent_version:Option<u64>,pub lineage:Lineage,pub created_at_us:u64,pub created_by:String,pub origin:Origin,pub owner:String,pub scope:Scope,pub objective:Objective,pub evaluation:EvaluationPlan,pub budget:GoalBudget,#[serde(default,skip_serializing_if="Option::is_none")]pub stop_conditions:Option<Vec<StopCondition>>,#[serde(default)]pub definition_hash:String}
fn origin_ref(v:&Option<String>)->Option<String>{v.clone()}
impl Origin{ pub fn reference(&self)->Option<String>{origin_ref(&self.ref_)} }

pub fn evaluation_plan_hash(plan:&EvaluationPlan)->Result<String,String>{let mut v=serde_json::to_value(plan).map_err(|e|e.to_string())?;if let Some(o)=v.as_object_mut(){o.remove("plan_hash");}hash_value(GOAL_EVALUATION_PLAN,&v)}
pub fn goal_definition_hash(def:&GoalDefinition)->Result<String,String>{let mut v=serde_json::to_value(def).map_err(|e|e.to_string())?;if let Some(o)=v.as_object_mut(){o.remove("definition_hash");}hash_value(GOAL_DEFINITION,&v)}
pub fn seal_plan(mut plan:EvaluationPlan)->Result<EvaluationPlan,String>{plan.plan_hash=evaluation_plan_hash(&plan)?;validate_plan(&plan)?;Ok(plan)}
pub fn seal_definition(mut def:GoalDefinition)->Result<GoalDefinition,String>{def.definition_hash=goal_definition_hash(&def)?;validate_definition(&def)?;Ok(def)}

pub fn validate_plan(plan:&EvaluationPlan)->Result<(),String>{
 if !good_len(&plan.plan_id,1,128)||plan.plan_version<1{return Err("invalid plan_id/plan_version".into())}
 if !matches!(plan.evaluator,EvaluatorRef::Operator){return Err("G1 RECUSE: only evaluator kind operator is implemented; trusted_program/registered_independent_evaluator are G2 NOT_IMPLEMENTED".into())}
 if plan.criteria.is_empty()||plan.criteria.len()>64{return Err("criteria must contain 1..=64".into())}
 let mut seen=std::collections::BTreeSet::new();
 for c in &plan.criteria{
  if !criterion_id(&c.id)||!seen.insert(c.id.clone()){return Err(format!("invalid or duplicate criterion id: {}",c.id))}
  if !good_len(&c.statement,1,2048){return Err("invalid criterion statement".into())}
  validate_rule(&c.rule)?;
  let q=&c.evidence_requirements;
  if q.min_refs<1||q.allowed_kinds.is_empty()||q.allowed_trust.is_empty(){return Err("invalid evidence_requirements".into())}
  if q.independent_of_candidate{return Err("G1 RECUSE: evidence_requirements.independent_of_candidate=true is NOT_IMPLEMENTED in operator-attestation G1 slice".into())}
  if !q.allowed_kinds.iter().any(|k|k=="operator_attestation")||!q.allowed_trust.iter().any(|t|t=="operator_attested"){return Err("G1 RECUSE: criterion evidence must allow operator_attestation/operator_attested".into())}
  for k in &q.allowed_kinds{if !["archive_commit","archive_node","host_event","effect_receipt","program_output","operator_attestation","independent_evaluation","model_observation"].contains(&k.as_str()){return Err("unknown evidence kind".into())}}
  for t in &q.allowed_trust{if !["host_verified","trusted_program","operator_attested","independent_evaluator","model_advisory"].contains(&t.as_str()){return Err("unknown trust class".into())}}
 }
 if plan.protected_refs.is_some(){return Err("G1 RECUSE: evaluation.protected_refs is NOT_IMPLEMENTED in G1 operator-attestation slice".into())}
 if plan.acceptance_policy.max_report_age_us.is_some(){return Err("G1 RECUSE: acceptance_policy.max_report_age_us is NOT_IMPLEMENTED; omit/null required in G1".into())}
 let p=&plan.acceptance_policy;
 if p.mode=="preauthorized_evaluator"||p.auto_accept{return Err("G1 RECUSE: preauthorized_evaluator/auto_accept is NOT_IMPLEMENTED; only operator_only with auto_accept=false is allowed".into())}
 if p.mode!="operator_only"||!p.require_all_required||!p.require_single_report{return Err("G1 only operator_only, require_all_required=true, require_single_report=true supported".into())}
 if p.authorized_acceptors.is_empty()||p.authorized_acceptors.len()>16||p.authorized_acceptors.iter().any(|a|!good_len(a,1,256)){return Err("invalid authorized_acceptors".into())}
 if plan.plan_hash.is_empty()||evaluation_plan_hash(plan)?!=plan.plan_hash{return Err("plan_hash does not match GOAL-CANON/1 hash of plan".into())}
 Ok(())
}
fn validate_rule(rule:&Rule)->Result<(),String>{match rule{Rule::OperatorAttest=>Ok(()),Rule::Exact{expected}=>{if !expected{Err("G1 RECUSE: Rule::Exact expected=false predicate semantics are NOT_IMPLEMENTED; only expected=true operator attestation is supported".into())}else{Ok(())}},Rule::Threshold{metric,op,value}=>{if !good_len(metric,1,128){return Err("invalid threshold metric".into())}if !matches!(op.as_str(),">="|"<="|"=="){return Err("invalid threshold op".into())}if *value< -super::canonical::SAFE_INT_MAX||*value>super::canonical::SAFE_INT_MAX{return Err("threshold value outside safe integer".into())}Ok(())},Rule::AllOf{..}=>Err("G1 RECUSE: all_of rule is not implemented in operator-attested G1 slice".into())}}
pub fn validate_definition(def:&GoalDefinition)->Result<(),String>{
 if def.record_type!=GOAL_DEFINITION{return Err("record_type must be goal.definition.v1".into())}
 if !goal_id(&def.goal_id)||def.version<1{return Err("invalid goal_id/version".into())}
 if let Some(p)=def.parent_version{if p<1||p>=def.version{return Err("parent_version must be an earlier version".into())}}
 if def.version==1&&def.parent_version.is_some(){return Err("version1 parent_version must be null".into())}
 if def.lineage.parent_goal_id.is_some(){return Err("G1 same-goal version lineage requires lineage.parent_goal_id=null (cross-goal lineage not implemented)".into())}
 if def.lineage.parent_goal_id.as_deref().is_some_and(|id|!goal_id(id)){return Err("invalid lineage parent_goal_id".into())}
 if !token_ok(&def.created_by,256)||!token_ok(&def.owner,256){return Err("invalid created_by/owner".into())}
 if def.origin.kind!="operator"||!token_ok(&def.origin.actor,256)||def.origin.ref_.as_deref().is_some_and(|r|r.len()>512){return Err("G1 only operator origin allowed; invalid origin".into())}
 if def.created_by!=def.origin.actor||def.owner!=def.origin.actor{return Err("G1 operator-only definition created_by/owner/origin.actor must match".into())}
 if !good_len(&def.scope.namespace,1,256)||def.scope.entries.len()>256||def.scope.entries.iter().any(|e|!token_ok(&e.kind,128)||!good_len(&e.id,1,512)){return Err("invalid scope".into())}
 if !good_len(&def.objective.statement,1,8192)||def.objective.deliverables.is_empty()||def.objective.deliverables.len()>128{return Err("invalid objective".into())}
 for d in &def.objective.deliverables{if !good_len(&d.id,1,64)||!good_len(&d.description,1,2048){return Err("invalid deliverable".into())}}
 if def.objective.non_goals.as_ref().is_some_and(|v|v.len()>64||v.iter().any(|s|!good_len(s,1,1024))){return Err("invalid non_goals".into())}
 validate_plan(&def.evaluation)?;
 let b=&def.budget;if b.max_iterations<1||b.max_active_wall_ms<1||b.max_tokens<1||b.max_attempts_per_iteration<1||b.max_concurrent_bindings<1||b.max_no_progress_iterations<1{return Err("invalid budget bounds".into())}
 if b.max_cost_micros.is_some(){return Err("G1 RECUSE: budget.max_cost_micros enforcement is NOT_IMPLEMENTED; omit/null required in G1".into())}
 if def.stop_conditions.as_ref().is_some_and(|s|!s.is_empty()){return Err("G1 RECUSE: non-empty stop_conditions are NOT enforced in G1 offline slice; use []".into())}
 if let Some(s)=&def.stop_conditions{let mut seen=std::collections::BTreeSet::new();if s.len()>16{return Err("too many stop_conditions".into())}let enc=|x:&StopCondition|serde_json::to_value(x).unwrap().as_str().unwrap().to_owned();for x in s{if !seen.insert(enc(x)){return Err("duplicate stop_condition".into())}}}
 if def.definition_hash.len()!=64||goal_definition_hash(def)?!=def.definition_hash{return Err("definition_hash does not match GOAL-CANON/1 hash of definition".into())}
 Ok(())
}

#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct EvidenceRecord{pub record_type:String,pub evidence_id:String,pub record_hash:String,pub subject_hash:String,pub kind:String,pub trust:String,pub captured_by:String,pub produced_at_us:u64,pub resolved_at_us:u64,pub resolver_version:String,pub locator:ResourceRef,#[serde(default,skip_serializing_if="Option::is_none")]pub attestation_ref:Option<String>}
impl EvidenceRecord{pub fn hash(&self)->Result<String,String>{let mut v=serde_json::to_value(self).map_err(|e|e.to_string())?;if let Some(o)=v.as_object_mut(){o.remove("record_hash");}hash_value(GOAL_EVIDENCE_RECORD,&v)}}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct EvidenceRef{pub evidence_id:String,pub record_hash:String}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct EvidenceManifest{pub record_type:String,pub manifest_id:String,pub goal_id:String,pub goal_version:u64,pub plan_hash:String,pub iteration_id:u64,pub items:Vec<EvidenceRef>,pub manifest_hash:String}
impl EvidenceManifest{pub fn hash(&self)->Result<String,String>{let mut v=serde_json::to_value(self).map_err(|e|e.to_string())?;if let Some(o)=v.as_object_mut(){o.remove("manifest_hash");}hash_value(GOAL_EVIDENCE_MANIFEST,&v)}}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct EvaluationResult{pub criterion_id:String,pub outcome:String,#[serde(default,skip_serializing_if="Option::is_none")]pub observed_int:Option<i64>,#[serde(default,skip_serializing_if="Option::is_none")]pub metric:Option<String>,pub proof_refs:Vec<String>,#[serde(default,skip_serializing_if="Option::is_none")]pub reason:Option<String>}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(tag="kind",rename_all="snake_case",deny_unknown_fields)] pub enum ReportAuthority{OperatorAttested{operator_command_id:String,operator_event_id:String},HostEvaluationExecution{execution_id:String,receipt_hash:String}}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct EvaluationReport{pub record_type:String,pub report_id:String,pub goal_id:String,pub goal_version:u64,pub plan_hash:String,pub manifest_hash:String,pub authority:ReportAuthority,pub results:Vec<EvaluationResult>,pub overall:String,#[serde(default,skip_serializing_if="Option::is_none")]pub metrics:Option<Value>,pub report_hash:String}
impl EvaluationReport{pub fn hash(&self)->Result<String,String>{let mut v=serde_json::to_value(self).map_err(|e|e.to_string())?;if let Some(o)=v.as_object_mut(){o.remove("report_hash");}hash_value(GOAL_EVALUATION_REPORT,&v)}}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct DecisionAuthority{pub kind:String,pub actor:String}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct AcceptanceDecision{pub record_type:String,pub acceptance_id:String,pub goal_id:String,pub goal_version:u64,pub plan_hash:String,pub report_id:String,pub report_hash:String,pub evidence_manifest_hash:String,pub decision:String,pub authority:DecisionAuthority,pub decided_at_us:u64,pub actor_authority_seq:u64,pub state_revision_before:u64,pub state_revision_after:u64,pub decision_hash:String}
impl AcceptanceDecision{pub fn hash(&self)->Result<String,String>{let mut v=serde_json::to_value(self).map_err(|e|e.to_string())?;if let Some(o)=v.as_object_mut(){o.remove("decision_hash");}hash_value(GOAL_ACCEPTANCE_DECISION,&v)}}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct AcceptanceInvalidation{pub record_type:String,pub invalidation_id:String,pub goal_id:String,pub goal_version:u64,pub acceptance_id:String,pub acceptance_hash:String,pub invalidated_at_us:u64,pub invalidator_kind:String,pub invalidator_actor:String,pub reason:String,pub state_revision_before:u64,pub state_revision_after:u64,pub invalidation_hash:String}
impl AcceptanceInvalidation{pub fn hash(&self)->Result<String,String>{let mut v=serde_json::to_value(self).map_err(|e|e.to_string())?;if let Some(o)=v.as_object_mut(){o.remove("invalidation_hash");}hash_value(GOAL_ACCEPTANCE_INVALIDATION,&v)}}
#[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(rename_all="snake_case")] pub enum GoalStatus{Proposed,Active,Paused,Achieved,Abandoned,Superseded}
impl GoalStatus{pub fn as_str(&self)->&'static str{match self{Self::Proposed=>"proposed",Self::Active=>"active",Self::Paused=>"paused",Self::Achieved=>"achieved",Self::Abandoned=>"abandoned",Self::Superseded=>"superseded"}}}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct GoalStateRecord{pub record_type:String,pub goal_id:String,pub version:u64,pub status:GoalStatus,pub revision:u64,pub epoch:u64,pub standing:bool,pub updated_at_us:u64,#[serde(default,skip_serializing_if="Option::is_none")]pub status_reason:Option<String>,#[serde(default,skip_serializing_if="Option::is_none")]pub accepted_acceptance_id:Option<String>}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct GoalCommandEnvelope{pub record_type:String,pub command_id:String,pub actor:String,pub expected_revision:u64,#[serde(default,skip_serializing_if="Option::is_none")]pub expected_epoch:Option<u64>,#[serde(default)]pub action:String,#[serde(default)]pub payload:Value}
pub fn canonical_record(v:&impl Serialize)->Result<String,String>{let x=serde_json::to_value(v).map_err(|e|e.to_string())?;canonicalize_value(&x)}
pub fn state_to_json(st:&GoalStateRecord)->Value{serde_json::to_value(st).unwrap_or(json!({}))}
pub fn valid_hex(s:&str)->bool{sha256_hex(s)}
