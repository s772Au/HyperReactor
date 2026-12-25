//! PHASE122 minimal offline operator CLI for the G1 Goals core.
//! Explicit local SQLite path + explicit host-supplied operator identity only.
//! No Host/config/model/network/effects/bindings/iterations/auto/evaluator.
use hyperreactor_kernel::host::goals::{
    ledger::{GoalLedgerInspection, inspect_goal_ledger_read_only, read_goal_states_read_only},
    GoalCommandEnvelope, GoalLedger, GoalStateRecord, GOAL_COMMAND,
};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const EXIT_OK: i32 = 0;
const EXIT_CONFIG: i32 = 2;
const USAGE: &str = "usage: hr-host goals <subcommand> --db <path> --operator <name> [options]\n  apply  --command-file <strict-json-goal-command-or-array> [--atomic] (default sequential/non-atomic; --atomic all-or-nothing batch)\n  verify (read-only full chain/state/command verification summary)\n  status [--goal <goal-id>] (read-only verification plus latest state metadata)";
const ACTIONS: [&str; 8] = ["CreateProposal", "Activate", "Pause", "Resume", "Abandon", "InvalidateAcceptance", "RecordOperatorEvidence", "Accept"];
const RECUSE_ACTIONS: [&str; 5] = ["Bind", "Unbind", "BeginIteration", "EndIteration", "RevokeAuthority"];

fn error(code: &str, message: &str) -> i32 {
    let body = json!({"operation":"goals","valid":false,"error":{"code":code,"message":message}});
    eprintln!("hr-host: goals error {body}");
    EXIT_CONFIG
}
fn valid_operator(op: &str) -> bool {
    !op.is_empty() && op.len() <= 128 && op.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}
fn valid_command_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}
fn now_us() -> Result<u64, &'static str> {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| "host clock is before the Unix epoch")?;
    u64::try_from(d.as_micros()).map_err(|_| "host clock microseconds overflow")
}
#[derive(Default)]
struct Opts { db: Option<PathBuf>, operator: Option<String>, command_file: Option<PathBuf>, goal: Option<String>, atomic: bool }
fn parse_opts(args: &[String], allow_command: bool, allow_goal: bool) -> Result<Opts, &'static str> {
    let mut o = Opts::default(); let mut i = 0usize;
    while i < args.len() {
        let flag = args[i].as_str(); i += 1;
        let value = |i: &mut usize| -> Result<String, &'static str> { if *i >= args.len() { return Err("option is missing its value"); } let v = args[*i].clone(); *i += 1; Ok(v) };
        match flag {
            "--db" => { if o.db.is_some() { return Err("duplicate --db option"); } o.db = Some(PathBuf::from(value(&mut i)?)); }
            "--operator" => { if o.operator.is_some() { return Err("duplicate --operator option"); } o.operator = Some(value(&mut i)?); }
            "--command-file" if allow_command => { if o.command_file.is_some() { return Err("duplicate --command-file option"); } o.command_file = Some(PathBuf::from(value(&mut i)?)); }
            "--atomic" if allow_command => { if o.atomic { return Err("duplicate --atomic option"); } o.atomic = true; }
            "--goal" if allow_goal => { if o.goal.is_some() { return Err("duplicate --goal option"); } o.goal = Some(value(&mut i)?); }
            _ => return Err("unknown or misplaced goals option (only documented options are accepted)"),
        }
    }
    if o.db.is_none() { return Err("missing --db <path>"); }
    if o.operator.is_none() { return Err("missing --operator <name>"); }
    if allow_command && o.command_file.is_none() { return Err("missing --command-file <strict-json-command-path>"); }
    Ok(o)
}
fn check_common(o: &Opts) -> Result<(PathBuf, String), i32> {
    let db = o.db.clone().unwrap();
    if db.to_string_lossy().trim().is_empty() { return Err(error("invalid_argument", "--db requires a non-empty explicit local path")); }
    let op = o.operator.clone().unwrap();
    if !valid_operator(&op) { return Err(error("invalid_argument", "--operator must be 1..=128 ASCII letters/digits/._:- (host-supplied, never inferred)")); }
    Ok((db, op))
}
fn classify_read_error(e: &str) -> (&'static str, &'static str) {
    if e.contains("actor differs from configured ledger operator") { ("operator_mismatch", "configured operator does not match stored ledger commands") }
    else if e.contains("WAL sidecar") || e.contains("active writer") { ("ledger_busy", "goal ledger has a WAL sidecar or active writer; read-only inspect requires a cleanly closed database") }
    else if e.contains("failclosed") || e.contains("tampered") || e.contains("corrupt") || e.contains("integrity") || e.contains("unsupported schema") { ("ledger_verification_failed", "goal ledger failed bounded read-only verification") }
    else if e.contains("not a database") || e.contains("no such table") || e.contains("unable to open") || e.contains("SQL") || e.contains("sqlite") { ("ledger_unreadable", "goal ledger database could not be read/verified") }
    else { ("ledger_invalid", "goal ledger failed read-only verification") }
}
fn classify_core_error(action: &str, e: &str) -> (&'static str, &'static str) {
    if e.contains("CAS epoch conflict") { return ("cas_epoch_conflict", "expected_epoch does not match the current ledger epoch"); }
    if e.contains("CAS conflict") { return ("cas_conflict", "expected_revision does not match the current ledger revision"); }
    if e.contains("operator authentication required") { return ("operator_mismatch", "command actor must equal the configured operator"); }
    if e.contains("G1 RECUSE") { return ("g1_recuse", "action or policy is not implemented in the G1 operator-only slice"); }
    if e.contains("command_id") && e.contains("conflict") { return ("command_id_conflict", "command_id was reused with a different request"); }
    if e.contains("failclosed") || e.contains("tampered") || e.contains("corrupt") || e.contains("integrity_check") || e.contains("unsupported schema") { return ("ledger_verification_failed", "goal ledger failed integrity/verification checks"); }
    if e.contains("already owned or lock error") || e.contains("database is locked") || e.contains("database is busy") { return ("ledger_busy", "goal ledger is already owned by another writer or could not be locked"); }
    if action == "CreateProposal" && (e.contains("payload invalid GoalDefinition") || e.contains("definition") || e.contains("plan") || e.contains("criterion") || e.contains("lineage") || e.contains("operator-only") || e.contains("G1 RECUSE") || e.contains("invalid budget") || e.contains("scope") || e.contains("objective")) { return ("invalid_definition", "definition failed G1 canonical hash or operator-only semantic validation"); }
    if action == "RecordOperatorEvidence" { return ("evidence_rejected", "operator evidence command was rejected by G1 validation"); }
    if action == "Accept" { return ("acceptance_rejected", "acceptance command failed exact-all-criteria/evidence/rule validation"); }
    if e.contains("already exists") { return ("immutable_conflict", "immutable record already exists; use a new command_id/ID or read-only status"); }
    if e.contains("already invalidated") { return ("immutable_conflict", "acceptance was already invalidated; use a new version/report/evidence"); }
    if e.contains("cannot") || e.contains("unable to open") || e.contains("SQL") || e.contains("sqlite") || e.starts_with("goal ledger:") { return ("ledger_runtime_error", "goal ledger database operation failed"); }
    ("command_rejected", "goal command was rejected by G1 validation (CAS/state/idempotence/payload rules)")
}
fn command_json_error(kind: &str) -> i32 {
    error("invalid_command_json", kind)
}
fn parse_commands(text: &str) -> Result<Vec<GoalCommandEnvelope>, &'static str> {
    let v: Value = serde_json::from_str(text).map_err(|_| "command file is not strict JSON")?;
    let items: Vec<Value> = match v { Value::Array(a) => { if a.is_empty() || a.len() > 64 { return Err("command file array must contain 1..=64 strict GoalCommandEnvelope objects"); } a }, other @ Value::Object(_) => vec![other], _ => return Err("command file must be one GoalCommandEnvelope object or a non-empty array of them") };
    let mut out = Vec::with_capacity(items.len());
    for item in items { let cmd: GoalCommandEnvelope = serde_json::from_value(item).map_err(|_| "command object has missing/unknown/wrong-typed fields; expected strict GoalCommandEnvelope with deny_unknown_fields")?; out.push(cmd); }
    Ok(out)
}
fn state_summary(s: &GoalStateRecord) -> Value {
    json!({"goal_id":s.goal_id,"version":s.version,"status":s.status,"revision":s.revision,"epoch":s.epoch,"standing":s.standing,"status_reason":s.status_reason,"accepted_acceptance_id":s.accepted_acceptance_id,"updated_at_us":s.updated_at_us})
}
fn read_only(rest: Vec<String>, status_mode: bool) -> i32 {
    let o = match parse_opts(&rest, false, status_mode) { Ok(o) => o, Err(m) => return error("invalid_argument", m) };
    let (db, op) = match check_common(&o) { Ok(v) => v, Err(c) => return c };
    if o.goal.as_deref().is_some_and(|g| g.trim().is_empty()) { return error("invalid_argument", "--goal requires a non-empty goal id"); }
    match std::fs::metadata(&db) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return error("ledger_unreadable", "goal ledger path is not a regular file; read-only check created nothing"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return error("ledger_missing", "existing goal ledger database was not found; read-only check created nothing"),
        Err(_) => return error("ledger_unreadable", "goal ledger metadata could not be read"),
    }
    if status_mode {
        match read_goal_states_read_only(&db, &op) {
            Ok((inspection, states)) => {
                let states: Vec<GoalStateRecord> = match o.goal.as_deref() { Some(g) => states.into_iter().filter(|s| s.goal_id == g).collect(), None => states };
                if o.goal.is_some() && states.is_empty() { return error("not_found", "no state exists for the requested goal"); }
                let out = json!({"operation":"goals","subcommand":"status","read_only":true,"valid":true,"ledger":inspection,"states":states.iter().map(state_summary).collect::<Vec<_>>()});
                println!("hr-host: goals status {out}"); EXIT_OK
            }
            Err(e) => { let (code, msg) = classify_read_error(&e); error(code, msg) }
        }
    } else {
        match inspect_goal_ledger_read_only(&db, &op) {
            Ok(inspection) => { println!("hr-host: goals verify {}", json!({"operation":"goals","subcommand":"verify","read_only":true,"valid":true,"ledger":inspection})); EXIT_OK }
            Err(e) => { let (code, msg) = classify_read_error(&e); error(code, msg) }
        }
    }
}
fn apply(rest: Vec<String>) -> i32 {
    let o = match parse_opts(&rest, true, false) { Ok(o) => o, Err(m) => return error("invalid_argument", m) };
    let (db, op) = match check_common(&o) { Ok(v) => v, Err(c) => return c };
    let text = match std::fs::read_to_string(o.command_file.as_ref().unwrap()) { Ok(t) => t, Err(_) => return error("command_file_unreadable", "strict goal command file could not be read") };
    let commands = match parse_commands(&text) { Ok(c) => c, Err(m) => return command_json_error(m) };
    // Validate CLI-level identity/envelope/action before opening (and possibly creating) a ledger.
    for c in &commands {
        if c.record_type != GOAL_COMMAND { return command_json_error("command object record_type must be goal.command.v1"); }
        if !valid_command_id(&c.command_id) { return command_json_error("command_id must be 1..=128 ASCII letters/digits/._:-"); }
        if c.actor != op { return error("operator_mismatch", "strict command actor must equal --operator; CLI never overrides the actor"); }
        if RECUSE_ACTIONS.contains(&c.action.as_str()) { return error("g1_recuse", "bindings/iterations/revocation are not implemented in the offline G1 operator slice"); }
        if !ACTIONS.contains(&c.action.as_str()) { return command_json_error("unknown command action; only G1 operator-only actions are accepted"); }
    }
    let now = match now_us() { Ok(t) => t, Err(m) => return error("clock_unavailable", m) };
    let mut ledger = match GoalLedger::open(&db, &op) {
        Ok(l) => l,
        Err(e) => { let (code, msg) = classify_core_error("open", &e); return error(code, msg); }
    };
    if o.atomic {
        return match ledger.apply_atomic_batch(&commands, now) {
            Ok(results) => { let body = json!({"operation":"goals","subcommand":"apply","read_only":false,"atomic":true,"valid":true,"processed":results.len(),"results":results}); println!("hr-host: goals apply {body}"); EXIT_OK }
            Err(err) => {
                let action = commands.get(err.failed_index).map(|c| c.action.as_str()).unwrap_or("batch");
                let (code, msg) = classify_core_error(action, &err.message);
                let body = json!({"operation":"goals","read_only":false,"atomic":true,"valid":false,"rolled_back":true,"processed":0,"failed_index":err.failed_index,"error":{"code":code,"message":msg}});
                eprintln!("hr-host: goals error {body}"); EXIT_CONFIG
            }
        };
    }
    let mut results = Vec::new();
    for (index, command) in commands.iter().enumerate() {
        match ledger.apply(command, now) {
            Ok(result) => results.push(result),
            Err(e) => {
                let (code, msg) = classify_core_error(&command.action, &e);
                let body = json!({"operation":"goals","read_only":false,"atomic":false,"valid":false,"processed":index,"failed_index":index,"error":{"code":code,"message":msg}});
                eprintln!("hr-host: goals error {body}");
                return EXIT_CONFIG;
            }
        }
    }
    let body = json!({"operation":"goals","subcommand":"apply","read_only":false,"atomic":false,"valid":true,"processed":results.len(),"results":results});
    println!("hr-host: goals apply {body}");
    EXIT_OK
}
/// Entry point after the top-level `goals` word.
pub fn run(args: &[String]) -> i32 {
    if args.is_empty() { return error("invalid_argument", "missing goals subcommand; use apply|verify|status"); }
    if args[0] == "--help" || args[0] == "-h" || args[0] == "help" || args.iter().skip(1).any(|a| a == "--help" || a == "-h") { println!("{USAGE}"); return EXIT_OK; }
    let rest = args[1..].to_vec();
    match args[0].as_str() {
        "apply" => apply(rest),
        "verify" => read_only(rest, false),
        "status" => read_only(rest, true),
        _ => error("invalid_argument", "unknown goals subcommand; use apply|verify|status"),
    }
}
