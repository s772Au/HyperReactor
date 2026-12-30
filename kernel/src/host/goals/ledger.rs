//! G1 operator-only offline GoalLedger: SQLite WAL FULL, single-writer lock,
//! immutable append-only records, hash-chained audit, CAS revisions/epochs and
//! command_id idempotence. No Host/Trigger/Program/Macro binding, iterations,
//! dispatch/effects, model tools, auto_accept or evaluator receipts are wired.
use super::canonical::{hash_value, hash_without_hash_field};
use super::schema::*;
use rusqlite::{params,Connection,OpenFlags,OptionalExtension,Transaction,TransactionBehavior};
use serde::{Deserialize,Serialize};
use serde_json::{json,Value};
use std::{fs::{self,OpenOptions},io::Write,path::{Path,PathBuf},time::Duration};

const GENESIS:&str="0000000000000000000000000000000000000000000000000000000000000000";
const SCHEMA_VERSION:&str="2";
fn db<E:std::fmt::Display>(e:E)->String{format!("goal ledger: {e}")}
fn event_id_for(seq:u64,command_id:&str)->String{format!("audit:{seq}:{command_id}")}
fn short_id(cmd:&str)->String{crate::checkpoint::hex_bytes(&crate::native::sha256(cmd.as_bytes()))[..24].to_owned()}

#[derive(Clone,Debug,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalAuditEvent{pub seq:u64,pub event_id:String,pub command_id:String,pub action:String,pub actor:String,pub goal_id:Option<String>,pub goal_version:Option<u64>,pub payload_hash:String,pub state_digest:Option<String>,pub recorded_at_us:u64,pub prev_hash:String,pub record_hash:String}
impl GoalAuditEvent{pub fn compute_hash(&self)->Result<String,String>{let v=serde_json::to_value(self).map_err(db)?;hash_without_hash_field(GOAL_AUDIT_EVENT,&v,"record_hash")}}
#[derive(Clone,Debug,PartialEq,Eq)] pub struct GoalBatchError{pub failed_index:usize,pub message:String}
impl std::fmt::Display for GoalBatchError{fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{write!(f,"atomic goal batch failed at index {}: {}",self.failed_index,self.message)}}

#[derive(Deserialize)] #[serde(deny_unknown_fields)] struct TargetPayload{pub goal_id:String,pub version:u64}
#[derive(Deserialize)] #[serde(deny_unknown_fields)] struct InvalidatePayload{pub goal_id:String,pub version:u64,pub reason:String}
#[derive(Deserialize)] #[serde(deny_unknown_fields)] struct EvidencePayload{pub goal_id:String,pub version:u64,pub evidence_id:String,pub subject_hash:String,pub locator:ResourceRef}
#[derive(Deserialize)] #[serde(deny_unknown_fields)] struct AcceptPayload{pub goal_id:String,pub version:u64,pub report_id:String,pub evidence_ids:Vec<String>,pub results:Vec<EvaluationResult>}

pub struct GoalLedger{conn:Connection,path:PathBuf,lock_path:PathBuf,operator:String}
impl std::fmt::Debug for GoalLedger{fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{f.debug_struct("GoalLedger").field("path",&self.path).field("operator",&self.operator).finish()}}
impl Drop for GoalLedger{fn drop(&mut self){let _=fs::remove_file(&self.lock_path);}}

impl GoalLedger{
 pub fn open(path:impl AsRef<Path>,operator:&str)->Result<Self,String>{
  if !token_ok(operator,256){return Err("goal ledger operator identity must be 1..=256 non-control bytes".into())}
  let path=path.as_ref().to_path_buf();if let Some(parent)=path.parent()&&!parent.as_os_str().is_empty(){fs::create_dir_all(parent).map_err(db)?;}
  let mut name=path.file_name().map(|n|n.to_string_lossy().into_owned()).unwrap_or_else(||"goals".into());name.push_str(".lock");let lock_path=path.with_file_name(name);
  let mut lock=OpenOptions::new().write(true).create_new(true).open(&lock_path).map_err(|e|format!("goal ledger path already owned or lock error ({}): {e}",lock_path.display()))?;let _=writeln!(lock,"{}",std::process::id());drop(lock);
  let conn=match Connection::open(&path).map_err(db){Ok(c)=>c,Err(e)=>{let _=fs::remove_file(&lock_path);return Err(e)}};
  let mut ledger=GoalLedger{conn,path:path.clone(),lock_path:lock_path.clone(),operator:operator.to_owned()};
  let initialized=(||->Result<(),String>{
   ledger.conn.busy_timeout(Duration::from_millis(250)).map_err(db)?;
   ledger.conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;").map_err(db)?;
   let existing:i64=ledger.conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table'",[],|r|r.get(0)).map_err(db)?;
   if existing==0{ledger.initialize()?;}else{let version:Option<String>=ledger.conn.query_row("SELECT value FROM goal_meta WHERE key='schema_version'",[],|r|r.get(0)).optional().map_err(db)?;if version.as_deref()!=Some(SCHEMA_VERSION){return Err("goal ledger failclosed: missing or unsupported schema_version".into())}ledger.verify()?;ledger.recover_active_to_paused()?;}
   Ok(())
  })();
  match initialized{Ok(())=>Ok(ledger),Err(e)=>Err(e)}
 }
 fn initialize(&mut self)->Result<(),String>{
  self.conn.execute_batch("
   CREATE TABLE goal_meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
   CREATE TABLE goal_definitions(goal_id TEXT NOT NULL,version INTEGER NOT NULL,definition_json TEXT NOT NULL,definition_hash TEXT NOT NULL,PRIMARY KEY(goal_id,version));
   CREATE TABLE goal_evidence(evidence_id TEXT PRIMARY KEY,goal_id TEXT NOT NULL,goal_version INTEGER NOT NULL,record_json TEXT NOT NULL,record_hash TEXT NOT NULL);
   CREATE TABLE goal_manifests(manifest_id TEXT PRIMARY KEY,goal_id TEXT NOT NULL,goal_version INTEGER NOT NULL,manifest_json TEXT NOT NULL,manifest_hash TEXT NOT NULL);
   CREATE TABLE goal_reports(report_id TEXT PRIMARY KEY,goal_id TEXT NOT NULL,goal_version INTEGER NOT NULL,report_json TEXT NOT NULL,report_hash TEXT NOT NULL,manifest_hash TEXT NOT NULL);
   CREATE TABLE goal_acceptances(acceptance_id TEXT PRIMARY KEY,goal_id TEXT NOT NULL,goal_version INTEGER NOT NULL,decision_json TEXT NOT NULL,decision_hash TEXT NOT NULL,report_id TEXT NOT NULL);
   CREATE TABLE goal_invalidations(invalidation_id TEXT PRIMARY KEY,goal_id TEXT NOT NULL,goal_version INTEGER NOT NULL,acceptance_id TEXT NOT NULL,invalidation_json TEXT NOT NULL,invalidation_hash TEXT NOT NULL);
   CREATE TABLE goal_states(goal_id TEXT NOT NULL,version INTEGER NOT NULL,revision INTEGER NOT NULL,epoch INTEGER NOT NULL,status TEXT NOT NULL,status_reason TEXT,accepted_acceptance_id TEXT,standing INTEGER NOT NULL,updated_at_us INTEGER NOT NULL,audit_seq INTEGER NOT NULL,record_json TEXT NOT NULL,PRIMARY KEY(goal_id,version,revision));
   CREATE TABLE goal_commands(command_id TEXT PRIMARY KEY,request_hash TEXT NOT NULL,result_json TEXT NOT NULL,actor TEXT NOT NULL,action TEXT NOT NULL,request_json TEXT NOT NULL);
   CREATE TABLE goal_audit(seq INTEGER PRIMARY KEY,event_json TEXT NOT NULL);
   INSERT INTO goal_meta(key,value) VALUES('schema_version','2');
  ").map_err(db)?;
  for table in ["goal_definitions","goal_evidence","goal_manifests","goal_reports","goal_acceptances","goal_invalidations","goal_states","goal_commands","goal_audit"]{
   for op in ["UPDATE","DELETE"]{self.conn.execute_batch(&format!("CREATE TRIGGER goals_{table}_no_{op} BEFORE {op} ON {table} BEGIN SELECT RAISE(ABORT,'immutable goal ledger record'); END;")).map_err(db)?;}
  }
  Ok(())
 }
 fn verify(&self)->Result<(),String>{verify_connection(&self.conn,&self.operator)}
 fn recover_active_to_paused(&mut self)->Result<(),String>{
  let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db)?;
  let active=latest_states_with_status(&tx,GoalStatus::Active)?;
  if active.is_empty(){return Ok(())}
  let mut seq=next_audit_seq(&tx)?;
  for st in active{
   let rev=st.revision+1;let ep=next_goal_epoch(&tx,&st.goal_id)?;let paused=GoalStateRecord{record_type:GOAL_STATE.to_owned(),goal_id:st.goal_id.clone(),version:st.version,status:GoalStatus::Paused,revision:rev,epoch:ep,standing:false,updated_at_us:0,status_reason:Some("restart_recovery".into()),accepted_acceptance_id:None};
   insert_state(&tx,&paused,seq)?;
   let cmd=format!("restart:{}:v{}:r{}",st.goal_id,st.version,rev);let payload_hash=hash_value("goal.restart_transition.v1",&json!({"previous_revision":st.revision,"epoch":ep}))?;
   append_audit(&tx,seq,&cmd,"RestartPause","operator-restart",&st.goal_id,st.version,&payload_hash,0)?;seq+=1;
  }
  tx.commit().map_err(db)
 }
 pub fn operator(&self)->&str{&self.operator}
 pub fn definition(&self,goal_id:&str,version:u64)->Result<Option<GoalDefinition>,String>{let raw:Option<String>=self.conn.query_row("SELECT definition_json FROM goal_definitions WHERE goal_id=?1 AND version=?2",params![goal_id,version as i64],|r|r.get(0)).optional().map_err(db)?;match raw{Some(s)=>serde_json::from_str(&s).map(Some).map_err(db),None=>Ok(None)}}
 pub fn state(&self,goal_id:&str,version:u64)->Result<Option<GoalStateRecord>,String>{let tx_state=self.conn.query_row("SELECT record_json FROM goal_states WHERE goal_id=?1 AND version=?2 ORDER BY revision DESC LIMIT 1",params![goal_id,version as i64],|r|r.get::<_,String>(0)).optional().map_err(db)?;match tx_state{Some(s)=>serde_json::from_str(&s).map(Some).map_err(db),None=>Ok(None)}}
 pub fn state_history(&self,goal_id:&str,version:u64)->Result<Vec<GoalStateRecord>,String>{let mut stmt=self.conn.prepare("SELECT record_json FROM goal_states WHERE goal_id=?1 AND version=?2 ORDER BY revision").map_err(db)?;let rows=stmt.query_map(params![goal_id,version as i64],|r|r.get::<_,String>(0)).map_err(db)?;let mut out=Vec::new();for r in rows{out.push(serde_json::from_str(&r.map_err(db)?).map_err(db)?);}Ok(out)}
 pub fn evidence_record(&self,evidence_id:&str)->Result<Option<EvidenceRecord>,String>{let raw:Option<String>=self.conn.query_row("SELECT record_json FROM goal_evidence WHERE evidence_id=?1",[evidence_id],|r|r.get(0)).optional().map_err(db)?;match raw{Some(s)=>serde_json::from_str(&s).map(Some).map_err(db),None=>Ok(None)}}
 pub fn manifest(&self,id:&str)->Result<Option<EvidenceManifest>,String>{let raw:Option<String>=self.conn.query_row("SELECT manifest_json FROM goal_manifests WHERE manifest_id=?1",[id],|r|r.get(0)).optional().map_err(db)?;match raw{Some(s)=>serde_json::from_str(&s).map(Some).map_err(db),None=>Ok(None)}}
 pub fn report(&self,id:&str)->Result<Option<EvaluationReport>,String>{let raw:Option<String>=self.conn.query_row("SELECT report_json FROM goal_reports WHERE report_id=?1",[id],|r|r.get(0)).optional().map_err(db)?;match raw{Some(s)=>serde_json::from_str(&s).map(Some).map_err(db),None=>Ok(None)}}
 pub fn acceptance(&self,id:&str)->Result<Option<AcceptanceDecision>,String>{let raw:Option<String>=self.conn.query_row("SELECT decision_json FROM goal_acceptances WHERE acceptance_id=?1",[id],|r|r.get(0)).optional().map_err(db)?;match raw{Some(s)=>serde_json::from_str(&s).map(Some).map_err(db),None=>Ok(None)}}
 pub fn invalidations(&self,acceptance_id:&str)->Result<Vec<AcceptanceInvalidation>,String>{let mut stmt=self.conn.prepare("SELECT invalidation_json FROM goal_invalidations WHERE acceptance_id=?1 ORDER BY invalidation_id").map_err(db)?;let rows=stmt.query_map([acceptance_id],|r|r.get::<_,String>(0)).map_err(db)?;let mut out=Vec::new();for r in rows{out.push(serde_json::from_str(&r.map_err(db)?).map_err(db)?);}Ok(out)}
 pub fn audit_events(&self)->Result<Vec<GoalAuditEvent>,String>{let mut stmt=self.conn.prepare("SELECT event_json FROM goal_audit ORDER BY seq").map_err(db)?;let rows=stmt.query_map([],|r|r.get::<_,String>(0)).map_err(db)?;let mut out=Vec::new();for r in rows{out.push(serde_json::from_str(&r.map_err(db)?).map_err(db)?);}Ok(out)}
 pub fn acceptance_is_valid(&self,goal_id:&str,version:u64,acceptance_id:&str)->Result<bool,String>{let Some(acc)=self.acceptance(acceptance_id)? else{return Ok(false)};if acc.goal_id!=goal_id||acc.goal_version!=version{return Ok(false)}Ok(self.invalidations(acceptance_id)?.is_empty())}
 pub fn standing(&self,goal_id:&str,version:u64)->Result<bool,String>{let Some(st)=self.state(goal_id,version)? else{return Ok(false)};if !st.standing||st.status!=GoalStatus::Achieved{return Ok(false)}let Some(id)=st.accepted_acceptance_id.as_deref() else{return Ok(false)};self.acceptance_is_valid(goal_id,version,id)}

 fn prepare_command(operator:&str,command:&GoalCommandEnvelope)->Result<(String,String),String>{
  if command.record_type!=GOAL_COMMAND{return Err("record_type must be goal.command.v1".into())}
  if command.command_id.is_empty()||command.command_id.len()>128||!command.command_id.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'.'|b'_'|b':'|b'-'))||!command.actor.chars().all(|c|c.is_ascii_alphanumeric()||matches!(c,'.'|'_'|':'|'-')){return Err("invalid command_id/actor".into())}
  if command.actor!=operator{return Err(format!("operator authentication required: actor {} is not configured operator {}",command.actor,operator))}
  let request_hash=hash_value("goal.command_request.v1",&serde_json::to_value(command).map_err(db)?)?;
  let request_json=serde_json::to_string(command).map_err(db)?;
  Ok((request_hash,request_json))
 }
 fn apply_in_tx(operator:&str,tx:&Transaction<'_>,command:&GoalCommandEnvelope,now_us:u64,request_hash:&str,request_json:&str)->Result<Value,String>{
  let prior:Option<(String,String)>=tx.query_row("SELECT request_hash,result_json FROM goal_commands WHERE command_id=?1",[&command.command_id],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(db)?;
  if let Some((stored_hash,result_json))=prior{
   if stored_hash!=request_hash{return Err(format!("command_id {} conflict: reused with different request payload/action/CAS",command.command_id))}
   return serde_json::from_str(&result_json).map_err(db);
  }
  let (result,goal_id,version)=match command.action.as_str(){
   "CreateProposal"=>Self::apply_create(&operator,&tx,command,now_us)?,
   "Activate"=>{let p:TargetPayload=parse_payload(&command.payload)?;Self::apply_activate(&operator,&tx,command,now_us,&p.goal_id,p.version)?;(json!({"goal_id":p.goal_id,"version":p.version}),p.goal_id,p.version)},
   "Pause"=>{let p:TargetPayload=parse_payload(&command.payload)?;Self::apply_pause(&operator,&tx,command,now_us,&p.goal_id,p.version)?;(json!({"goal_id":p.goal_id,"version":p.version}),p.goal_id,p.version)},
   "Resume"=>{let p:TargetPayload=parse_payload(&command.payload)?;Self::apply_resume(&operator,&tx,command,now_us,&p.goal_id,p.version)?;(json!({"goal_id":p.goal_id,"version":p.version}),p.goal_id,p.version)},
   "Abandon"=>{let p:TargetPayload=parse_payload(&command.payload)?;Self::apply_abandon(&operator,&tx,command,now_us,&p.goal_id,p.version)?;(json!({"goal_id":p.goal_id,"version":p.version}),p.goal_id,p.version)},
   "InvalidateAcceptance"=>{let p:InvalidatePayload=parse_payload(&command.payload)?;Self::apply_invalidate(&operator,&tx,command,now_us,&p)?;(json!({"goal_id":p.goal_id,"version":p.version,"status":"paused","reason":p.reason}),p.goal_id,p.version)},
   "RecordOperatorEvidence"=>{let p:EvidencePayload=parse_payload(&command.payload)?;let r=Self::apply_record_evidence(&operator,&tx,command,now_us,&p)?;(r.clone(),p.goal_id,p.version)},
   "Accept"=>{let p:AcceptPayload=parse_payload(&command.payload)?;let r=Self::apply_accept(&operator,&tx,command,now_us,&p)?;(r,p.goal_id,p.version)},
   "Bind"|"Unbind"|"BeginIteration"|"EndIteration"=>return Err(format!("G1 RECUSE: action {} is NOT_IMPLEMENTED (no bindings/iterations in G1)",command.action)),
   "RevokeAuthority"=>return Err("G1 RECUSE: no model GoalAuthorityGrant exists; operator root authority cannot be revoked in G1".into()),
   other=>return Err(format!("unknown G1 goal action: {other}")),
  };
  let result=json!({"result":result});
  let txt=serde_json::to_string(&result).map_err(db)?;
  tx.execute("INSERT INTO goal_commands(command_id,request_hash,result_json,actor,action,request_json) VALUES(?1,?2,?3,?4,?5,?6)",params![command.command_id,request_hash,txt,command.actor,command.action,request_json]).map_err(db)?;
  let _=(goal_id,version);
  Ok(result)
 }
 /// Apply one operator command in its own immediate transaction (existing API).
 pub fn apply(&mut self,command:&GoalCommandEnvelope,now_us:u64)->Result<Value,String>{
  let operator=self.operator.to_owned();
  let (request_hash,request_json)=Self::prepare_command(&operator,command)?;
  let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db)?;
  let result=Self::apply_in_tx(&operator,&tx,command,now_us,&request_hash,&request_json)?;
  tx.commit().map_err(db)?;Ok(result)
 }
 /// Explicit all-or-nothing operator batch (1..=64 commands). Runs every
 /// command through the same typed/idempotence/CAS/lifecycle validation inside
 /// ONE immediate SQLite transaction; any validation/idempotence/CAS/core
 /// error drops the transaction (rollback) and returns Err with the failed
 /// index. No command/state/audit/evidence/report row from the batch remains.
 /// Idempotent replays inside the batch return stored results; conflict fails
 /// and rolls back. Restart recovery done by GoalLedger::open before this call
 /// is a separate committed ledger transition, not part of this rollback.
 pub fn apply_atomic_batch(&mut self,commands:&[GoalCommandEnvelope],now_us:u64)->Result<Vec<Value>,GoalBatchError>{
  if commands.is_empty()||commands.len()>64{return Err(GoalBatchError{failed_index:0,message:"atomic batch requires 1..=64 commands".into()})}
  let operator=self.operator.to_owned();
  let tx=self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|e|GoalBatchError{failed_index:0,message:db(e)})?;
  let mut results=Vec::with_capacity(commands.len());
  for (index,command) in commands.iter().enumerate(){
   let (request_hash,request_json)=match Self::prepare_command(&operator,command){Ok(v)=>v,Err(message)=>return Err(GoalBatchError{failed_index:index,message})};
   let result=match Self::apply_in_tx(&operator,&tx,command,now_us,&request_hash,&request_json){Ok(v)=>v,Err(message)=>return Err(GoalBatchError{failed_index:index,message})};
   results.push(result);
  }
  tx.commit().map_err(|e|GoalBatchError{failed_index:commands.len(),message:format!("commit failed: {}",db(e))})?;
  Ok(results)
 }

 fn apply_create(operator:&str,tx:&Transaction<'_>,cmd:&GoalCommandEnvelope,now:u64)->Result<(Value,String,u64),String>{
  let def:GoalDefinition=serde_json::from_value(cmd.payload.clone()).map_err(|e|format!("CreateProposal payload invalid GoalDefinition: {e}"))?;
  validate_definition(&def)?;if def.created_by!=operator||def.owner!=operator||def.origin.actor!=operator{return Err("G1 operator-only definition identity must equal configured operator".into())}if def.created_at_us>now{return Err("definition created_at_us cannot be future".into())}
  if !def.evaluation.acceptance_policy.authorized_acceptors.iter().any(|a|a==&operator){return Err("configured operator is not in authorized_acceptors".into())}
  let max=latest_version(tx,&def.goal_id)?;let latest_state=match max{Some(m)=>{if def.version!=m+1{return Err(format!("new proposal version must be {} (lineage parent_version {:?})",m+1,Some(m)))}if def.parent_version!=Some(m){return Err(format!("parent_version must equal {m}"))}get_state(tx,&def.goal_id,m)?.ok_or("missing latest state")?},None=>{if def.version!=1||def.parent_version.is_some(){return Err("new goal proposal must be version1 with parent_version null".into())}GoalStateRecord{record_type:GOAL_STATE.into(),goal_id:def.goal_id.clone(),version:0,status:GoalStatus::Proposed,revision:0,epoch:0,standing:false,updated_at_us:now,status_reason:None,accepted_acceptance_id:None}}};
  if cmd.expected_revision!=latest_state.revision{return Err(format!("CAS conflict: expected_revision {} != current revision {}",cmd.expected_revision,latest_state.revision))}if let Some(e)=cmd.expected_epoch{if e!=latest_state.epoch{return Err(format!("CAS epoch conflict: expected {e} != current {}",latest_state.epoch))}}
  if tx.query_row("SELECT 1 FROM goal_definitions WHERE goal_id=?1 AND version=?2",params![def.goal_id,def.version as i64],|_|Ok(())).optional().map_err(db)?.is_some(){return Err("definition already exists".into())}
  let json=serde_json::to_string(&def).map_err(db)?;tx.execute("INSERT INTO goal_definitions(goal_id,version,definition_json,definition_hash) VALUES(?1,?2,?3,?4)",params![def.goal_id,def.version as i64,json,def.definition_hash]).map_err(db)?;
  let initial_epoch=next_goal_epoch(tx,&def.goal_id)?;let seq=next_audit_seq(tx)?;
  let st=GoalStateRecord{record_type:GOAL_STATE.into(),goal_id:def.goal_id.clone(),version:def.version,status:GoalStatus::Proposed,revision:1,epoch:initial_epoch,standing:false,updated_at_us:now,status_reason:Some("proposed".into()),accepted_acceptance_id:None};insert_state(tx,&st,seq)?;
  let payload_hash=hash_value("goal.definition.v1",&serde_json::to_value(&def).map_err(db)?)?;append_audit(tx,seq,&cmd.command_id,&cmd.action,&cmd.actor,&def.goal_id,def.version,&payload_hash,now)?;
  Ok((json!({"goal_id":def.goal_id,"version":def.version,"status":"proposed","revision":1,"epoch":initial_epoch,"definition_hash":def.definition_hash}),def.goal_id.clone(),def.version))
 }
 fn get_active_target(tx:&Transaction<'_>,goal_id:&str,version:u64)->Result<(GoalDefinition,GoalStateRecord),String>{let def:GoalDefinition=tx.query_row("SELECT definition_json FROM goal_definitions WHERE goal_id=?1 AND version=?2",params![goal_id,version as i64],|r|r.get::<_,String>(0)).optional().map_err(db)?.ok_or("goal definition not found")?.as_str().pipe(parse_def)?;let st=get_state(tx,goal_id,version)?.ok_or("goal state not found")?;Ok((def,st))}
 fn check_cas(cmd:&GoalCommandEnvelope,st:&GoalStateRecord)->Result<(),String>{if cmd.expected_revision!=st.revision{return Err(format!("CAS conflict: expected_revision {} != current revision {}",cmd.expected_revision,st.revision))}if let Some(e)=cmd.expected_epoch{if e!=st.epoch{return Err(format!("CAS epoch conflict: expected {e} != current {}",st.epoch))}}Ok(())}
 fn apply_activate(_operator:&str,tx:&Transaction<'_>,cmd:&GoalCommandEnvelope,now:u64,gid:&str,version:u64)->Result<(),String>{
  let (def,st)=Self::get_active_target(tx,gid,version)?;if st.status!=GoalStatus::Proposed{return Err(format!("Activate requires proposed, current={}",st.status.as_str()))}Self::check_cas(cmd,&st)?;
  let max=latest_version(tx,gid)?.ok_or("goal missing")?;if version!=max{return Err(format!("Activate only newest proposed version {max} allowed"))}
  let seq=next_audit_seq(tx)?;let mut cur_rows=all_latest_states(tx,gid)?;
  for old in &cur_rows{if old.version==version{continue}if old.version>version&&matches!(old.status,GoalStatus::Active|GoalStatus::Paused){return Err("cannot activate older version over a newer live version".into())}}
  for old in cur_rows.drain(..){if old.version!=version&&matches!(old.status,GoalStatus::Proposed|GoalStatus::Active|GoalStatus::Paused){let sup_epoch=next_goal_epoch(tx,gid)?;let sup=GoalStateRecord{record_type:GOAL_STATE.into(),goal_id:gid.into(),version:old.version,status:GoalStatus::Superseded,revision:old.revision+1,epoch:sup_epoch,standing:false,updated_at_us:now,status_reason:Some("new_version_activated".into()),accepted_acceptance_id:None};insert_state(tx,&sup,seq)?;}}
  let active_epoch=next_goal_epoch(tx,gid)?;let active=GoalStateRecord{record_type:GOAL_STATE.into(),goal_id:gid.into(),version,status:GoalStatus::Active,revision:st.revision+1,epoch:active_epoch,standing:false,updated_at_us:now,status_reason:None,accepted_acceptance_id:None};insert_state(tx,&active,seq)?;
  let payload_hash=hash_value("goal.activate.v1",&json!({"goal_id":gid,"version":version,"plan_hash":def.evaluation.plan_hash}))?;append_audit(tx,seq,&cmd.command_id,&cmd.action,&cmd.actor,gid,version,&payload_hash,now)?;Ok(())
 }
 fn apply_pause(_operator:&str,tx:&Transaction<'_>,cmd:&GoalCommandEnvelope,now:u64,gid:&str,version:u64)->Result<(),String>{let (_,st)=Self::get_active_target(tx,gid,version)?;if st.status!=GoalStatus::Active{return Err(format!("Pause requires active, current={}",st.status.as_str()))}Self::check_cas(cmd,&st)?;let seq=next_audit_seq(tx)?;let ep=next_goal_epoch(tx,gid)?;let ns=GoalStateRecord{record_type:GOAL_STATE.into(),goal_id:gid.into(),version,status:GoalStatus::Paused,revision:st.revision+1,epoch:ep,standing:false,updated_at_us:now,status_reason:Some("operator_pause".into()),accepted_acceptance_id:None};insert_state(tx,&ns,seq)?;let ph=hash_value("goal.pause.v1",&json!({"goal_id":gid,"version":version}))?;append_audit(tx,seq,&cmd.command_id,&cmd.action,&cmd.actor,gid,version,&ph,now)?;Ok(())}
 fn apply_resume(_operator:&str,tx:&Transaction<'_>,cmd:&GoalCommandEnvelope,now:u64,gid:&str,version:u64)->Result<(),String>{
  let (_,st)=Self::get_active_target(tx,gid,version)?;if st.status!=GoalStatus::Paused{return Err(format!("Resume requires paused, current={}",st.status.as_str()))}Self::check_cas(cmd,&st)?;
  let reason=st.status_reason.as_deref().unwrap_or("");let allowed=matches!(reason,"operator_pause"|"restart_recovery"|"authority_revoked")||(reason.starts_with("acceptance_invalidated:")&&matches!(reason.trim_start_matches("acceptance_invalidated:"),"evidence_tampered"|"evidence_missing"|"operator_reconsideration"));
  if !allowed{return Err(format!("Resume refused: pause reason {reason:?} is not in G1 allowlist (evaluator_trust_revoked/evidence_authority_revoked/plan errors require new version)"))}
  if latest_version(tx,gid)?!=Some(version){return Err("Resume only for newest version; older paused versions are superseded by activation".into())}
  let seq=next_audit_seq(tx)?;let ep=next_goal_epoch(tx,gid)?;let ns=GoalStateRecord{record_type:GOAL_STATE.into(),goal_id:gid.into(),version,status:GoalStatus::Active,revision:st.revision+1,epoch:ep,standing:false,updated_at_us:now,status_reason:None,accepted_acceptance_id:None};insert_state(tx,&ns,seq)?;let ph=hash_value("goal.resume.v1",&json!({"goal_id":gid,"version":version,"epoch":ns.epoch}))?;append_audit(tx,seq,&cmd.command_id,&cmd.action,&cmd.actor,gid,version,&ph,now)?;Ok(())
 }
 fn apply_abandon(_operator:&str,tx:&Transaction<'_>,cmd:&GoalCommandEnvelope,now:u64,gid:&str,version:u64)->Result<(),String>{let (_,st)=Self::get_active_target(tx,gid,version)?;if !matches!(st.status,GoalStatus::Proposed|GoalStatus::Active|GoalStatus::Paused){return Err(format!("Abandon not allowed from {}",st.status.as_str()))}Self::check_cas(cmd,&st)?;let seq=next_audit_seq(tx)?;let ep=next_goal_epoch(tx,gid)?;let ns=GoalStateRecord{record_type:GOAL_STATE.into(),goal_id:gid.into(),version,status:GoalStatus::Abandoned,revision:st.revision+1,epoch:ep,standing:false,updated_at_us:now,status_reason:Some("operator_abandon".into()),accepted_acceptance_id:None};insert_state(tx,&ns,seq)?;let ph=hash_value("goal.abandon.v1",&json!({"goal_id":gid,"version":version}))?;append_audit(tx,seq,&cmd.command_id,&cmd.action,&cmd.actor,gid,version,&ph,now)?;Ok(())}
 fn apply_record_evidence(operator:&str,tx:&Transaction<'_>,cmd:&GoalCommandEnvelope,now:u64,p:&EvidencePayload)->Result<Value,String>{
  let (_,st)=Self::get_active_target(tx,&p.goal_id,p.version)?;Self::check_cas(cmd,&st)?;
  if !good_evidence_id(&p.evidence_id)||!valid_hex(&p.subject_hash)||!good_locator(&p.locator){return Err("invalid operator evidence fields".into())}
  if tx.query_row("SELECT 1 FROM goal_evidence WHERE evidence_id=?1",[&p.evidence_id],|_|Ok(())).optional().map_err(db)?.is_some(){return Err("evidence_id already exists (immutable)".into())}
  let seq=next_audit_seq(tx)?;let evidence_id=event_id_for(seq,&cmd.command_id);let mut rec=EvidenceRecord{record_type:GOAL_EVIDENCE_RECORD.into(),evidence_id:p.evidence_id.clone(),record_hash:String::new(),subject_hash:p.subject_hash.clone(),kind:"operator_attestation".into(),trust:"operator_attested".into(),captured_by:operator.to_owned(),produced_at_us:now,resolved_at_us:now,resolver_version:"host-evidence-resolver/1".into(),locator:p.locator.clone(),attestation_ref:Some(evidence_id)};rec.record_hash=rec.hash()?;
  let json=serde_json::to_string(&rec).map_err(db)?;tx.execute("INSERT INTO goal_evidence(evidence_id,goal_id,goal_version,record_json,record_hash) VALUES(?1,?2,?3,?4,?5)",params![rec.evidence_id,p.goal_id,p.version as i64,json,rec.record_hash]).map_err(db)?;
  let ph=hash_value("goal.evidence_record.v1",&serde_json::to_value(&rec).map_err(db)?)?;append_audit(tx,seq,&cmd.command_id,&cmd.action,&cmd.actor,&p.goal_id,p.version,&ph,now)?;
  Ok(json!({"evidence_id":rec.evidence_id,"record_hash":rec.record_hash,"kind":rec.kind,"trust":rec.trust,"captured_by":rec.captured_by}))
 }
 fn apply_accept(operator:&str,tx:&Transaction<'_>,cmd:&GoalCommandEnvelope,now:u64,p:&AcceptPayload)->Result<Value,String>{
  let (def,st)=Self::get_active_target(tx,&p.goal_id,p.version)?;if st.status!=GoalStatus::Active{return Err(format!("Accept requires active status, current={}",st.status.as_str()))}Self::check_cas(cmd,&st)?;
  if !def.evaluation.acceptance_policy.authorized_acceptors.iter().any(|a|a==&operator){return Err("configured operator is not authorized to accept".into())}
  let plan=&def.evaluation;if p.results.len()!=plan.criteria.len(){return Err(format!("Accept exact-all-criteria: expected {} results, got {}",plan.criteria.len(),p.results.len()))}
  if !good_len_evid(&p.report_id){return Err("invalid report_id".into())}
  if tx.query_row("SELECT 1 FROM goal_reports WHERE report_id=?1",[&p.report_id],|_|Ok(())).optional().map_err(db)?.is_some(){return Err("report_id already exists (immutable; invalidated reports cannot be reaccepted)".into())}
  if p.evidence_ids.is_empty()||p.evidence_ids.len()>4096{return Err("evidence_ids must be 1..=4096".into())}
  let mut seen=std::collections::HashSet::with_capacity(p.evidence_ids.len());for id in &p.evidence_ids{if !seen.insert(id.as_str()){return Err("duplicate evidence_ids entry".into())}}
  let mut evidence=Vec::with_capacity(p.evidence_ids.len());
  {
   let mut ev_stmt=tx.prepare("SELECT record_json,goal_id,goal_version FROM goal_evidence WHERE evidence_id=?1").map_err(db)?;
   for id in &p.evidence_ids{
    let ev:Option<(String,String,i64)>=ev_stmt.query_row([id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(db)?;
    let Some((js,bound_goal,gv))=ev else{return Err(format!("missing evidence_id {id}"))};
    let rec:EvidenceRecord=serde_json::from_str(&js).map_err(db)?;
    if rec.kind!="operator_attestation"||rec.trust!="operator_attested"||rec.captured_by!=operator{return Err(format!("evidence {id} is not operator-attested by configured operator"))}
    if rec.record_hash!=rec.hash()?{return Err(format!("evidence {id} record hash mismatch"))}
    if bound_goal!=p.goal_id||gv!=p.version as i64{return Err(format!("evidence {id} belongs to another goal/version"))}
    if rec.produced_at_us>now||rec.resolved_at_us>now{return Err(format!("evidence {id} has future host-attested time"))}
    evidence.push(rec);
   }
  }
  let ev_by_id:std::collections::HashMap<&str,&EvidenceRecord>=evidence.iter().map(|e|(e.evidence_id.as_str(),e)).collect();
  let mut results_seen=std::collections::HashSet::with_capacity(plan.criteria.len());let mut used_refs=std::collections::HashSet::with_capacity(p.evidence_ids.len());let mut normalized=Vec::with_capacity(plan.criteria.len());
  for crit in &plan.criteria{let matches:Vec<&EvaluationResult>=p.results.iter().filter(|r|r.criterion_id==crit.id).collect();if matches.len()!=1{return Err(format!("criterion {} must have exactly one result",crit.id))}let r=matches[0];if !results_seen.insert(crit.id.as_str()){return Err("duplicate criterion result".into())}if !matches!(r.outcome.as_str(),"pass"|"fail"|"inconclusive"){return Err("invalid result outcome".into())}if r.reason.as_ref().is_some_and(|s|s.len()>2048){return Err("result reason too long".into())}if r.outcome!="pass"{return Err(format!("Accept /1 requires ALL criteria pass; {} outcome {}",crit.id,r.outcome))}
   let q=&crit.evidence_requirements;let kind_ok=q.allowed_kinds.iter().any(|k|k=="operator_attestation");let trust_ok=q.allowed_trust.iter().any(|t|t=="operator_attested");if !kind_ok||!trust_ok{return Err(format!("criterion {} evidence_requirements do not allow operator attestation",crit.id))}
   if r.proof_refs.is_empty(){return Err(format!("criterion {} missing proof_refs",crit.id))}let mut unique=std::collections::HashSet::with_capacity(r.proof_refs.len());for proof in &r.proof_refs{let Some(&ev)=ev_by_id.get(proof.as_str()) else{return Err(format!("criterion {} proof_ref {} not in evidence_ids",crit.id,proof))};if !q.allowed_kinds.iter().any(|k|k==&ev.kind)||!q.allowed_trust.iter().any(|t|t==&ev.trust){return Err(format!("criterion {} proof {} kind/trust not allowed",crit.id,proof))}if let Some(max_age)=q.max_age_us{if now.saturating_sub(ev.produced_at_us)>max_age{return Err(format!("criterion {} proof {} older than max_age_us",crit.id,proof))}}unique.insert(proof.as_str());used_refs.insert(proof.as_str());}
   if (unique.len() as u64) < q.min_refs{return Err(format!("criterion {} needs {} unique proof_refs, got {}",crit.id,q.min_refs,unique.len()))}
   match &crit.rule{Rule::OperatorAttest=>{},Rule::Exact{expected}=>{if !expected{return Err(format!("criterion {} exact expected=false cannot satisfy /1 all-pass",crit.id))}},Rule::Threshold{metric,op,value}=>{let Some(observed)=r.observed_int else{return Err(format!("criterion {} threshold missing observed_int",crit.id))};if r.metric.as_deref()!=Some(metric.as_str()){return Err(format!("criterion {} threshold metric mismatch",crit.id))}let ok=match op.as_str(){">="=>observed>=*value,"<="=>observed<=*value,"=="=>observed==*value,_=>false};if !ok{return Err(format!("criterion {} threshold not satisfied",crit.id))}},Rule::AllOf{..}=>return Err("all_of not implemented G1".into())}
   normalized.push(r.clone());
  }
  if results_seen.len()!=p.results.len(){return Err("extra result not matching any criterion".into())}if used_refs.len()!=p.evidence_ids.len(){return Err("evidence_ids contains evidence not referenced by any proof_refs".into())}
  let audit_seq=next_audit_seq(tx)?;let entry_id=event_id_for(audit_seq,&cmd.command_id);let manifest_id=format!("manifest:{}",short_id(&cmd.command_id));if tx.query_row("SELECT 1 FROM goal_manifests WHERE manifest_id=?1",[&manifest_id],|_|Ok(())).optional().map_err(db)?.is_some(){return Err("manifest_id collision; use new command_id".into())}
  let items:Vec<EvidenceRef>=p.evidence_ids.iter().map(|id|EvidenceRef{evidence_id:id.clone(),record_hash:ev_by_id[id.as_str()].record_hash.clone()}).collect();
  let mut manifest=EvidenceManifest{record_type:GOAL_EVIDENCE_MANIFEST.into(),manifest_id:manifest_id.clone(),goal_id:p.goal_id.clone(),goal_version:p.version,plan_hash:plan.plan_hash.clone(),iteration_id:0,items,manifest_hash:String::new()};manifest.manifest_hash=manifest.hash()?;
  let mut report=EvaluationReport{record_type:GOAL_EVALUATION_REPORT.into(),report_id:p.report_id.clone(),goal_id:p.goal_id.clone(),goal_version:p.version,plan_hash:plan.plan_hash.clone(),manifest_hash:manifest.manifest_hash.clone(),authority:ReportAuthority::OperatorAttested{operator_command_id:cmd.command_id.clone(),operator_event_id:entry_id.clone()},results:normalized,overall:"pass".into(),metrics:None,report_hash:String::new()};report.report_hash=report.hash()?;
  let acceptance_id=format!("accept:{}",short_id(&cmd.command_id));if tx.query_row("SELECT 1 FROM goal_acceptances WHERE acceptance_id=?1",[&acceptance_id],|_|Ok(())).optional().map_err(db)?.is_some(){return Err("acceptance_id collision; use new command_id".into())}
  let revision_after=st.revision+1;let mut decision=AcceptanceDecision{record_type:GOAL_ACCEPTANCE_DECISION.into(),acceptance_id:acceptance_id.clone(),goal_id:p.goal_id.clone(),goal_version:p.version,plan_hash:plan.plan_hash.clone(),report_id:report.report_id.clone(),report_hash:report.report_hash.clone(),evidence_manifest_hash:manifest.manifest_hash.clone(),decision:"accept".into(),authority:DecisionAuthority{kind:"operator".into(),actor:operator.to_owned()},decided_at_us:now,actor_authority_seq:audit_seq,state_revision_before:st.revision,state_revision_after:revision_after,decision_hash:String::new()};decision.decision_hash=decision.hash()?;
  let mj=serde_json::to_string(&manifest).map_err(db)?;tx.execute("INSERT INTO goal_manifests(manifest_id,goal_id,goal_version,manifest_json,manifest_hash) VALUES(?1,?2,?3,?4,?5)",params![manifest.manifest_id,p.goal_id,p.version as i64,mj,manifest.manifest_hash]).map_err(db)?;
  let rj=serde_json::to_string(&report).map_err(db)?;tx.execute("INSERT INTO goal_reports(report_id,goal_id,goal_version,report_json,report_hash,manifest_hash) VALUES(?1,?2,?3,?4,?5,?6)",params![report.report_id,p.goal_id,p.version as i64,rj,report.report_hash,manifest.manifest_hash]).map_err(db)?;
  let dj=serde_json::to_string(&decision).map_err(db)?;tx.execute("INSERT INTO goal_acceptances(acceptance_id,goal_id,goal_version,decision_json,decision_hash,report_id) VALUES(?1,?2,?3,?4,?5,?6)",params![decision.acceptance_id,p.goal_id,p.version as i64,dj,decision.decision_hash,report.report_id]).map_err(db)?;
  let achieved_epoch=next_goal_epoch(tx,&p.goal_id)?;let ns=GoalStateRecord{record_type:GOAL_STATE.into(),goal_id:p.goal_id.clone(),version:p.version,status:GoalStatus::Achieved,revision:revision_after,epoch:achieved_epoch,standing:true,updated_at_us:now,status_reason:None,accepted_acceptance_id:Some(acceptance_id.clone())};insert_state(tx,&ns,audit_seq)?;
  let ph=hash_value("goal.accept.v1",&serde_json::to_value(&decision).map_err(db)?)?;append_audit(tx,audit_seq,&cmd.command_id,&cmd.action,&cmd.actor,&p.goal_id,p.version,&ph,now)?;
  Ok(json!({"goal_id":p.goal_id,"version":p.version,"status":"achieved","revision":revision_after,"standing":true,"acceptance_id":acceptance_id,"decision_hash":decision.decision_hash,"report_id":report.report_id,"report_hash":report.report_hash,"manifest_id":manifest.manifest_id,"manifest_hash":manifest.manifest_hash}))
 }
 fn apply_invalidate(operator:&str,tx:&Transaction<'_>,cmd:&GoalCommandEnvelope,now:u64,p:&InvalidatePayload)->Result<(),String>{
  if !matches!(p.reason.as_str(),"evidence_tampered"|"evidence_missing"|"operator_reconsideration"|"evaluator_trust_revoked"|"evidence_authority_revoked"){return Err("unknown invalidation reason (not in frozen R2 enum)".into())}
  let (_,st)=Self::get_active_target(tx,&p.goal_id,p.version)?;if st.status!=GoalStatus::Achieved{return Err(format!("InvalidateAcceptance requires achieved, current={}",st.status.as_str()))}Self::check_cas(cmd,&st)?;
  let Some(acc_id)=st.accepted_acceptance_id.clone()else{return Err("achieved state has no accepted acceptance".into())};let acc_raw:Option<String>=tx.query_row("SELECT decision_json FROM goal_acceptances WHERE acceptance_id=?1",[&acc_id],|r|r.get(0)).optional().map_err(db)?;let acc:AcceptanceDecision=serde_json::from_str(&acc_raw.ok_or("accepted decision missing")?).map_err(db)?;let already:i64=tx.query_row("SELECT COUNT(*) FROM goal_invalidations WHERE acceptance_id=?1",[&acc_id],|r|r.get(0)).map_err(db)?;if already!=0{return Err("acceptance already invalidated".into())}
  let invalidation_id=format!("invalidate:{}",short_id(&cmd.command_id));if tx.query_row("SELECT 1 FROM goal_invalidations WHERE invalidation_id=?1",[&invalidation_id],|_|Ok(())).optional().map_err(db)?.is_some(){return Err("invalidation_id collision; use new command_id".into())}
  let before=st.revision;let after=before+1;let mut inv=AcceptanceInvalidation{record_type:GOAL_ACCEPTANCE_INVALIDATION.into(),invalidation_id:invalidation_id.clone(),goal_id:p.goal_id.clone(),goal_version:p.version,acceptance_id:acc_id.clone(),acceptance_hash:acc.decision_hash.clone(),invalidated_at_us:now,invalidator_kind:"operator".into(),invalidator_actor:operator.to_owned(),reason:p.reason.clone(),state_revision_before:before,state_revision_after:after,invalidation_hash:String::new()};inv.invalidation_hash=inv.hash()?;
  let ij=serde_json::to_string(&inv).map_err(db)?;tx.execute("INSERT INTO goal_invalidations(invalidation_id,goal_id,goal_version,acceptance_id,invalidation_json,invalidation_hash) VALUES(?1,?2,?3,?4,?5,?6)",params![inv.invalidation_id,p.goal_id,p.version as i64,acc_id,ij,inv.invalidation_hash]).map_err(db)?;
  let seq=next_audit_seq(tx)?;let ep=next_goal_epoch(tx,&p.goal_id)?;let ns=GoalStateRecord{record_type:GOAL_STATE.into(),goal_id:p.goal_id.clone(),version:p.version,status:GoalStatus::Paused,revision:after,epoch:ep,standing:false,updated_at_us:now,status_reason:Some(format!("acceptance_invalidated:{}",p.reason)),accepted_acceptance_id:None};insert_state(tx,&ns,seq)?;let ph=hash_value("goal.invalidate.v1",&serde_json::to_value(&inv).map_err(db)?)?;append_audit(tx,seq,&cmd.command_id,&cmd.action,&cmd.actor,&p.goal_id,p.version,&ph,now)?;Ok(())
 }
}
/// Read-only verification summary. Counts are structural metadata only; no
/// definition/evidence/report content or paths are returned.
#[derive(Clone,Debug,Serialize)]
pub struct GoalLedgerInspection{pub schema_version:u32,pub goals:u64,pub versions:u64,pub evidence_records:u64,pub manifests:u64,pub reports:u64,pub acceptances:u64,pub invalidations:u64,pub state_records:u64,pub commands:u64,pub audit_events:u64}

fn verify_connection(conn:&Connection,operator:&str)->Result<(),String>{
  let integrity:String=conn.query_row("PRAGMA integrity_check",[],|r|r.get(0)).map_err(db)?;if integrity!="ok"{return Err(format!("goal ledger failclosed: sqlite integrity_check={integrity}"));}
  let mut stmt=conn.prepare("SELECT definition_json,definition_hash FROM goal_definitions").map_err(db)?;let rows=stmt.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).map_err(db)?;
  for row in rows{let (text,stored)=row.map_err(db)?;let def:GoalDefinition=serde_json::from_str(&text).map_err(|e|format!("goal ledger failclosed: corrupt definition: {e}"))?;if def.definition_hash!=stored{return Err("goal ledger failclosed: tampered definition embedded/column hash mismatch".into())}validate_definition(&def).map_err(|e|format!("goal ledger failclosed: invalid definition evidence: {e}"))?;}
  {let mut st=conn.prepare("SELECT record_json,record_hash FROM goal_evidence").map_err(db)?;let rows=st.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).map_err(db)?;for row in rows{let (js,stored)=row.map_err(db)?;let rec:EvidenceRecord=serde_json::from_str(&js).map_err(|e|format!("goal ledger failclosed: corrupt evidence record: {e}"))?;if rec.record_hash!=stored||rec.hash()?!=rec.record_hash{return Err("goal ledger failclosed: tampered evidence embedded/column/computed hash mismatch".into())}}}
  {let mut st=conn.prepare("SELECT manifest_json,manifest_hash FROM goal_manifests").map_err(db)?;let rows=st.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).map_err(db)?;for row in rows{let (js,stored)=row.map_err(db)?;let rec:EvidenceManifest=serde_json::from_str(&js).map_err(|e|format!("goal ledger failclosed: corrupt evidence manifest: {e}"))?;if rec.manifest_hash!=stored||rec.hash()?!=rec.manifest_hash{return Err("goal ledger failclosed: tampered evidence manifest embedded/column/computed hash mismatch".into())}}}
  {let mut st=conn.prepare("SELECT report_json,report_hash FROM goal_reports").map_err(db)?;let rows=st.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).map_err(db)?;for row in rows{let (js,stored)=row.map_err(db)?;let rec:EvaluationReport=serde_json::from_str(&js).map_err(|e|format!("goal ledger failclosed: corrupt report: {e}"))?;if rec.report_hash!=stored||rec.hash()?!=rec.report_hash{return Err("goal ledger failclosed: tampered evaluation report embedded/column/computed hash mismatch".into())}}}
  {let mut st=conn.prepare("SELECT decision_json,decision_hash FROM goal_acceptances").map_err(db)?;let rows=st.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).map_err(db)?;for row in rows{let (js,stored)=row.map_err(db)?;let rec:AcceptanceDecision=serde_json::from_str(&js).map_err(|e|format!("goal ledger failclosed: corrupt acceptance decision: {e}"))?;if rec.decision_hash!=stored||rec.hash()?!=rec.decision_hash{return Err("goal ledger failclosed: tampered acceptance decision embedded/column/computed hash mismatch".into())}}}
  {let mut st=conn.prepare("SELECT invalidation_json,invalidation_hash FROM goal_invalidations").map_err(db)?;let rows=st.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).map_err(db)?;for row in rows{let (js,stored)=row.map_err(db)?;let rec:AcceptanceInvalidation=serde_json::from_str(&js).map_err(|e|format!("goal ledger failclosed: corrupt invalidation: {e}"))?;if rec.invalidation_hash!=stored||rec.hash()?!=rec.invalidation_hash{return Err("goal ledger failclosed: tampered acceptance invalidation embedded/column/computed hash mismatch".into())}}}
  let mut stmt=conn.prepare("SELECT event_json FROM goal_audit ORDER BY seq").map_err(db)?;let rows=stmt.query_map([],|r|r.get::<_,String>(0)).map_err(db)?;let mut expected_seq=1u64;let mut events:Vec<GoalAuditEvent>=Vec::new();
  for row in rows{let text=row.map_err(db)?;let ev:GoalAuditEvent=serde_json::from_str(&text).map_err(|e|format!("goal ledger failclosed: corrupt audit event: {e}"))?;if ev.seq!=expected_seq{return Err(format!("goal ledger failclosed: audit seq {} != expected {expected_seq}",ev.seq))}let prev=events.last().map_or(GENESIS,|e|e.record_hash.as_str());if ev.prev_hash!=prev{return Err(format!("goal ledger failclosed: audit prev hash mismatch at seq {}",ev.seq))}if ev.record_hash!=ev.compute_hash()?{return Err(format!("goal ledger failclosed: audit record hash mismatch at seq {}",ev.seq))}expected_seq+=1;events.push(ev);}
  if events.len()>0{let stored:i64=conn.query_row("SELECT COUNT(*) FROM goal_audit",[],|r|r.get(0)).map_err(db)?;if stored as usize!=events.len(){return Err("goal ledger failclosed: audit count mismatch".into())}}
  verify_states_commands(&conn,&events,operator)?;
  Ok(())
}

fn count_rows(conn:&Connection,sql:&str)->Result<u64,String>{let n:i64=conn.query_row(sql,[],|r|r.get(0)).map_err(db)?;u64::try_from(n).map_err(|_| "goal ledger negative count".to_owned())}
fn inspection_for(conn:&Connection)->Result<GoalLedgerInspection,String>{Ok(GoalLedgerInspection{schema_version:2,goals:count_rows(conn,"SELECT COUNT(DISTINCT goal_id) FROM goal_definitions")?,versions:count_rows(conn,"SELECT COUNT(*) FROM goal_definitions")?,evidence_records:count_rows(conn,"SELECT COUNT(*) FROM goal_evidence")?,manifests:count_rows(conn,"SELECT COUNT(*) FROM goal_manifests")?,reports:count_rows(conn,"SELECT COUNT(*) FROM goal_reports")?,acceptances:count_rows(conn,"SELECT COUNT(*) FROM goal_acceptances")?,invalidations:count_rows(conn,"SELECT COUNT(*) FROM goal_invalidations")?,state_records:count_rows(conn,"SELECT COUNT(*) FROM goal_states")?,commands:count_rows(conn,"SELECT COUNT(*) FROM goal_commands")?,audit_events:count_rows(conn,"SELECT COUNT(*) FROM goal_audit")?})}
fn sqlite_uri_path(path:&Path)->Result<String,String>{let abs=std::path::absolute(path).map_err(db)?;let mut s=abs.to_string_lossy().replace('\\', "/");if !s.starts_with('/'){s.insert(0,'/');}let mut out=String::with_capacity(s.len()+32);for b in s.bytes(){if b.is_ascii_alphanumeric()||matches!(b,b'/'|b':'|b'-'|b'_'|b'.'|b'~'){out.push(b as char);}else{out.push_str(&format!("%{b:02X}"));}}Ok(out)}
fn open_read_only_connection(path:&Path)->Result<Connection,String>{
 let mut wal_name=path.file_name().map(|n|n.to_string_lossy().into_owned()).unwrap_or_else(||"goals".into());wal_name.push_str("-wal");let wal=path.with_file_name(wal_name);if wal.exists(){return Err("goal ledger failclosed: WAL sidecar present; read-only inspect requires a cleanly closed database with no active writer".into())}
 let uri=format!("file://{}?mode=ro&immutable=1",sqlite_uri_path(path)?);let conn=Connection::open_with_flags(uri,OpenFlags::SQLITE_OPEN_READ_ONLY|OpenFlags::SQLITE_OPEN_URI|OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(db)?;conn.busy_timeout(Duration::from_millis(250)).map_err(db)?;Ok(conn)
}
/// Inspect/verify an existing GoalLedger strictly read-only. Opens SQLite with
/// READ_ONLY (never creates a DB/WAL), takes no writer process lock, never
/// auto-pauses active states and never runs recovery writes. Applies the same
/// full hash/state/command/audit verification as GoalLedger::open and reads
/// only counts; missing/malformed/unsupported/wrong-operator ledgers fail closed.
pub fn inspect_goal_ledger_read_only(path:&Path,operator:&str)->Result<GoalLedgerInspection,String>{
 if !token_ok(operator,256){return Err("goal ledger operator identity must be 1..=256 non-control bytes".into())}
 let conn=open_read_only_connection(path)?;
 let version:Option<String>=conn.query_row("SELECT value FROM goal_meta WHERE key='schema_version'",[],|r|r.get(0)).optional().map_err(db)?;if version.as_deref()!=Some(SCHEMA_VERSION){return Err("goal ledger failclosed: missing or unsupported schema_version".into())}
 verify_connection(&conn,operator)?;inspection_for(&conn)
}
/// Read-only status: full verification plus the latest GoalStateRecord per
/// (goal_id,version). Never auto-pauses or writes; returns only structural
/// state metadata, not definitions/evidence/report payloads.
pub fn read_goal_states_read_only(path:&Path,operator:&str)->Result<(GoalLedgerInspection,Vec<GoalStateRecord>),String>{
 if !token_ok(operator,256){return Err("goal ledger operator identity must be 1..=256 non-control bytes".into())}
 let conn=open_read_only_connection(path)?;
 let version:Option<String>=conn.query_row("SELECT value FROM goal_meta WHERE key='schema_version'",[],|r|r.get(0)).optional().map_err(db)?;if version.as_deref()!=Some(SCHEMA_VERSION){return Err("goal ledger failclosed: missing or unsupported schema_version".into())}
 verify_connection(&conn,operator)?;let inspection=inspection_for(&conn)?;
 let mut stmt=conn.prepare("SELECT g.record_json FROM goal_states g INNER JOIN (SELECT goal_id,version,MAX(revision) AS mr FROM goal_states GROUP BY goal_id,version) m ON g.goal_id=m.goal_id AND g.version=m.version AND g.revision=m.mr ORDER BY g.goal_id,g.version").map_err(db)?;let rows=stmt.query_map([],|r|r.get::<_,String>(0)).map_err(db)?;let mut states=Vec::new();for row in rows{states.push(serde_json::from_str(&row.map_err(db)?).map_err(db)?);}Ok((inspection,states))
}

fn verify_states_commands(conn:&Connection,events:&[GoalAuditEvent],operator:&str)->Result<(),String>{
 let mut ev_by_cmd:std::collections::HashMap<&str,Option<&GoalAuditEvent>>=std::collections::HashMap::with_capacity(events.len());
 for ev in events{
  match ev_by_cmd.entry(ev.command_id.as_str()){
   std::collections::hash_map::Entry::Vacant(slot)=>{slot.insert(Some(ev));}
   std::collections::hash_map::Entry::Occupied(mut slot)=>{slot.insert(None);}
  }
 }
 let mut stmt=conn.prepare("SELECT command_id,request_hash,result_json,actor,action,request_json FROM goal_commands ORDER BY command_id").map_err(db)?;let rows=stmt.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,String>(5)?))).map_err(db)?;
 let mut commands:std::collections::HashMap<String,(String,String)> = std::collections::HashMap::new();
 for row in rows{let (id,req_hash,result_json,actor,action,request_json)=row.map_err(db)?;
  if id.is_empty()||id.len()>128||!id.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'.'|b'_'|b':'|b'-')){return Err("goal ledger failclosed: invalid stored command_id".into())}
  if actor!=operator{return Err("goal ledger failclosed: stored command actor differs from configured ledger operator".into())}
  let cmd:GoalCommandEnvelope=serde_json::from_str(&request_json).map_err(|e|format!("goal ledger failclosed: corrupt stored command request: {e}"))?;
  if cmd.record_type!=GOAL_COMMAND||cmd.command_id!=id||cmd.actor!=actor||cmd.action!=action{return Err("goal ledger failclosed: command columns differ from embedded request".into())}
  if hash_value("goal.command_request.v1",&serde_json::to_value(&cmd).map_err(db)?)?!=req_hash{return Err("goal ledger failclosed: stored command request_hash mismatch".into())}
  if !matches!(action.as_str(),"CreateProposal"|"Activate"|"Pause"|"Resume"|"Abandon"|"InvalidateAcceptance"|"Accept"|"RecordOperatorEvidence"){return Err("goal ledger failclosed: stored command action not in implemented G1 set".into())}
  let result:Value=serde_json::from_str(&result_json).map_err(|e|format!("goal ledger failclosed: corrupt stored command result: {e}"))?;if !result.get("result").is_some(){return Err("goal ledger failclosed: stored command result missing result field".into())}
  let Some(Some(ev))=ev_by_cmd.get(id.as_str()).copied() else{return Err(format!("goal ledger failclosed: command {id} does not map to exactly one audit event"))};if ev.action!=action||ev.actor!=actor{return Err(format!("goal ledger failclosed: command/audit action/actor mismatch for {id}"))}
  let (target_id,target_ver)=match action.as_str(){"CreateProposal"=>{let d:GoalDefinition=serde_json::from_value(cmd.payload.clone()).map_err(db)?;(Some(d.goal_id),Some(d.version))},"Activate"|"Pause"|"Resume"|"Abandon"|"InvalidateAcceptance"|"Accept"|"RecordOperatorEvidence"=>{let gid=cmd.payload.get("goal_id").and_then(Value::as_str).map(str::to_owned);let ver=cmd.payload.get("version").and_then(Value::as_u64);(gid,ver)},_=>unreachable!()};
  if ev.goal_id!=target_id||ev.goal_version!=target_ver{return Err(format!("goal ledger failclosed: command/audit target mismatch for {id}"))}
  commands.insert(id,(actor,action));
 }
 for ev in events{if ev.action=="RestartPause"{if ev.goal_id.is_none()||ev.goal_version.is_none(){return Err("goal ledger failclosed: RestartPause audit missing goal target".into())}continue}let Some((actor,action))=commands.get(&ev.command_id)else{return Err(format!("goal ledger failclosed: audit seq {} has no stored command",ev.seq))};if actor!=&ev.actor||action!=&ev.action{return Err(format!("goal ledger failclosed: audit seq {} command attributes mismatch",ev.seq))}}

 let mut def_versions:Vec<(String,i64)>=Vec::new();
 let mut def_set:std::collections::HashSet<(String,i64)>=std::collections::HashSet::new();
 {
  let mut dst=conn.prepare("SELECT goal_id,version FROM goal_definitions ORDER BY goal_id,version").map_err(db)?;
  let drows=dst.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?))).map_err(db)?;
  for row in drows{let pair=row.map_err(db)?;def_set.insert(pair.clone());def_versions.push(pair);}
 }
 let mut stmt=conn.prepare("SELECT audit_seq,goal_id,version,revision,epoch,status,status_reason,accepted_acceptance_id,standing,updated_at_us,record_json FROM goal_states ORDER BY goal_id,version,revision").map_err(db)?;let rows=stmt.query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?,r.get::<_,i64>(4)?,r.get::<_,String>(5)?,r.get::<_,Option<String>>(6)?,r.get::<_,Option<String>>(7)?,r.get::<_,i64>(8)?,r.get::<_,i64>(9)?,r.get::<_,String>(10)?))).map_err(db)?;
 let mut groups:std::collections::BTreeMap<(String,i64),Vec<GoalStateRecord>> = std::collections::BTreeMap::new();let mut by_seq:std::collections::BTreeMap<i64,Vec<GoalStateRecord>> = std::collections::BTreeMap::new();let mut epochs_seen:std::collections::HashSet<(String,u64)> = std::collections::HashSet::new();let mut epochs_by_goal:std::collections::HashMap<String,Vec<u64>> = std::collections::HashMap::new();
 let mut acc_stmt=conn.prepare("SELECT goal_id,goal_version,decision_json FROM goal_acceptances WHERE acceptance_id=?1").map_err(db)?;
 for row in rows{let (audit_seq,gid,version,revision,epoch,status,reason,accepted,standing,updated,js)=row.map_err(db)?;
  let rec:GoalStateRecord=serde_json::from_str(&js).map_err(|e|format!("goal ledger failclosed: corrupt goal state record: {e}"))?;
  if rec.record_type!=GOAL_STATE||rec.goal_id!=gid||rec.version as i64!=version||rec.revision as i64!=revision||rec.epoch as i64!=epoch||rec.status.as_str()!=status||rec.status_reason!=reason||rec.accepted_acceptance_id!=accepted||rec.standing!=(standing!=0)||rec.updated_at_us as i64!=updated{return Err(format!("goal ledger failclosed: goal state columns differ from embedded record {gid} v{version} r{revision}"));}
  if !epochs_seen.insert((rec.goal_id.clone(),rec.epoch)){return Err(format!("goal ledger failclosed: duplicate/reused epoch {} for {}",rec.epoch,rec.goal_id));}epochs_by_goal.entry(rec.goal_id.clone()).or_default().push(rec.epoch);
  let has_acc=rec.accepted_acceptance_id.is_some();if rec.status==GoalStatus::Achieved{if !has_acc||!rec.standing{return Err("goal ledger failclosed: achieved state must be accepted and standing snapshotted".into())}}else if has_acc||rec.standing{return Err("goal ledger failclosed: non-achieved state must not carry accepted acceptance/standing".into())}
  if !def_set.contains(&(gid.clone(),version)){return Err("goal ledger failclosed: goal state has no matching definition".into())}
  if let Some(aid)=&rec.accepted_acceptance_id{let acc:Option<(String,i64,String)>=acc_stmt.query_row([aid],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(db)?;let Some((ag,av,ajs))=acc else{return Err("goal ledger failclosed: achieved state references missing acceptance".into())};if ag!=gid||av!=version{return Err("goal ledger failclosed: achieved state references acceptance of another goal/version".into())}let dec:AcceptanceDecision=serde_json::from_str(&ajs).map_err(db)?;if dec.decision!="accept"{return Err("goal ledger failclosed: achieved state acceptance is not accept".into())}}
  if audit_seq<1||audit_seq as usize>events.len(){return Err(format!("goal ledger failclosed: goal state {gid} v{version} r{revision} has invalid audit_seq {audit_seq}"))}
  let key=(gid,version);
  by_seq.entry(audit_seq).or_default().push(rec.clone());
  groups.entry(key).or_default().push(rec);
 }
 for (gid, mut es) in epochs_by_goal{es.sort_unstable();for (expected,actual) in es.iter().enumerate(){if *actual!=expected as u64{return Err(format!("goal ledger failclosed: non-contiguous goal epoch allocation for {gid}: expected {} got {}",expected,actual));}}}
 for v in groups.values(){let mut expected=1u64;for st in v{if st.revision!=expected{return Err(format!("goal ledger failclosed: non-contiguous state revisions for {} v{} expected {expected} got {}",st.goal_id,st.version,st.revision))}expected+=1;}let Some(latest)=v.last()else{return Err("goal ledger failclosed: empty state history group".into())};if latest.status==GoalStatus::Achieved{let aid=latest.accepted_acceptance_id.as_ref().ok_or_else(||"goal ledger failclosed: achieved state has no accepted acceptance".to_owned())?;let invalid:i64=conn.query_row("SELECT COUNT(*) FROM goal_invalidations WHERE acceptance_id=?1",[aid],|r|r.get(0)).map_err(db)?;if invalid!=0{return Err("goal ledger failclosed: current achieved state has invalidated acceptance".into())}}}
 for (gid,v) in def_versions{if !groups.contains_key(&(gid.clone(),v)){return Err(format!("goal ledger failclosed: definition {gid} v{v} has no state history"))}}
 for ev in events{let digest=match by_seq.get(&(ev.seq as i64)){Some(list)=>Some(hash_value("goal.audit_state_bundle.v1",&serde_json::to_value(list).map_err(db)?)?),None=>None};if digest!=ev.state_digest{return Err(format!("goal ledger failclosed: audit state bundle mismatch at seq {}",ev.seq))}}
 Ok(())
}
fn parse_def(s:&str)->Result<GoalDefinition,String>{serde_json::from_str(s).map_err(|e|format!("goal ledger corrupt definition: {e}"))}
fn parse_payload<T:serde::de::DeserializeOwned>(v:&Value)->Result<T,String>{serde_json::from_value(v.clone()).map_err(|e|format!("invalid payload: {e}"))}
trait Pipe:Sized{fn pipe<T>(self,f:impl FnOnce(Self)->T)->T{f(self)}}impl<T> Pipe for T{}
fn good_len_evid(s:&str)->bool{!s.is_empty()&&s.len()<=256&&!s.chars().any(|c|c.is_control())}
fn good_evidence_id(s:&str)->bool{good_len_evid(s)&&s.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'.'|b'_'|b':'|b'-'))}
fn good_locator(r:&ResourceRef)->bool{["workspace","archive_branch","archive_node","artifact_prefix","trigger","observer","program","macro","event","host_ledger","program_output","evaluation_output"].contains(&r.kind.as_str())&&!r.id.is_empty()&&r.id.len()<=512&&r.digest.as_deref().is_none_or(valid_hex)}
fn next_goal_epoch(tx:&Transaction<'_>,goal_id:&str)->Result<u64,String>{let max:Option<i64>=tx.query_row("SELECT MAX(epoch) FROM goal_states WHERE goal_id=?1",[goal_id],|r|r.get(0)).map_err(db)?;Ok(max.map(|x|(x as u64)+1).unwrap_or(0))}
fn latest_version(tx:&Transaction<'_>,goal_id:&str)->Result<Option<u64>,String>{let v:Option<i64>=tx.query_row("SELECT MAX(version) FROM goal_definitions WHERE goal_id=?1",[goal_id],|r|r.get(0)).map_err(db)?;Ok(v.map(|x|x as u64))}
fn latest_states_with_status(tx:&Transaction<'_>,status:GoalStatus)->Result<Vec<GoalStateRecord>,String>{let mut stmt=tx.prepare("SELECT g.record_json FROM goal_states g INNER JOIN (SELECT goal_id,version,MAX(revision) AS mr FROM goal_states GROUP BY goal_id,version) m ON g.goal_id=m.goal_id AND g.version=m.version AND g.revision=m.mr WHERE g.status=?1 ORDER BY g.goal_id,g.version").map_err(db)?;let rows=stmt.query_map([status.as_str()],|r|r.get::<_,String>(0)).map_err(db)?;let mut out=Vec::new();for r in rows{out.push(serde_json::from_str(&r.map_err(db)?).map_err(db)?);}Ok(out)}
fn all_latest_states(tx:&Transaction<'_>,goal_id:&str)->Result<Vec<GoalStateRecord>,String>{let mut stmt=tx.prepare("SELECT g.record_json FROM goal_states g INNER JOIN (SELECT version,MAX(revision) AS mr FROM goal_states WHERE goal_id=?1 GROUP BY version) m ON g.version=m.version AND g.revision=m.mr WHERE g.goal_id=?1 ORDER BY g.version").map_err(db)?;let rows=stmt.query_map([goal_id],|r|r.get::<_,String>(0)).map_err(db)?;let mut out=Vec::new();for r in rows{out.push(serde_json::from_str(&r.map_err(db)?).map_err(db)?);}Ok(out)}
fn get_state(tx:&Transaction<'_>,goal_id:&str,version:u64)->Result<Option<GoalStateRecord>,String>{let raw:Option<String>=tx.query_row("SELECT record_json FROM goal_states WHERE goal_id=?1 AND version=?2 ORDER BY revision DESC LIMIT 1",params![goal_id,version as i64],|r|r.get(0)).optional().map_err(db)?;match raw{Some(s)=>serde_json::from_str(&s).map(Some).map_err(db),None=>Ok(None)}}
fn insert_state(tx:&Transaction<'_>,st:&GoalStateRecord,audit_seq:u64)->Result<(),String>{let js=serde_json::to_string(st).map_err(db)?;tx.execute("INSERT INTO goal_states(goal_id,version,revision,epoch,status,status_reason,accepted_acceptance_id,standing,updated_at_us,audit_seq,record_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",params![st.goal_id,st.version as i64,st.revision as i64,st.epoch as i64,st.status.as_str(),st.status_reason,st.accepted_acceptance_id,st.standing as i64,st.updated_at_us as i64,audit_seq as i64,js]).map_err(db)?;Ok(())}
fn next_audit_seq(tx:&Transaction<'_>)->Result<u64,String>{let max:Option<i64>=tx.query_row("SELECT MAX(seq) FROM goal_audit",[],|r|r.get(0)).map_err(db)?;Ok(max.unwrap_or(0) as u64+1)}
fn append_audit(tx:&Transaction<'_>,seq:u64,command_id:&str,action:&str,actor:&str,goal_id:&str,version:u64,payload_hash:&str,now:u64)->Result<GoalAuditEvent,String>{
 let prev:Option<String>=tx.query_row("SELECT json_extract(event_json,'$.record_hash') FROM goal_audit WHERE seq=?1",[(seq - 1) as i64],|r|r.get(0)).optional().map_err(db)?;let prev=if seq==1{GENESIS.to_owned()}else{prev.ok_or("audit chain missing previous row")?};
 let mut state_values:Vec<Value>=Vec::new();{let mut st=tx.prepare("SELECT record_json FROM goal_states WHERE audit_seq=?1 ORDER BY goal_id,version,revision").map_err(db)?;let rows=st.query_map([seq as i64],|r|r.get::<_,String>(0)).map_err(db)?;for row in rows{state_values.push(serde_json::from_str(&row.map_err(db)?).map_err(db)?);}}let state_digest=if state_values.is_empty(){None}else{Some(hash_value("goal.audit_state_bundle.v1",&Value::Array(state_values))?)};
 let mut ev=GoalAuditEvent{seq,event_id:event_id_for(seq,command_id),command_id:command_id.into(),action:action.into(),actor:actor.into(),goal_id:Some(goal_id.into()),goal_version:Some(version),payload_hash:payload_hash.into(),state_digest,recorded_at_us:now,prev_hash:prev,record_hash:String::new()};ev.record_hash=ev.compute_hash()?;let js=serde_json::to_string(&ev).map_err(db)?;tx.execute("INSERT INTO goal_audit(seq,event_json) VALUES(?1,?2)",params![seq as i64,js]).map_err(db)?;Ok(ev)
}
