#[cfg(windows)]
struct Cleanup(std::path::PathBuf);

#[cfg(windows)]
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    use hyperreactor_kernel::{
        Decision, Kernel, Rights, entries::*, managed::*, native::Language, programs::*,
        signals::Poll, triggers::*,
    };
    use serde_json::json;
    use std::{
        io::{BufRead, BufReader, Write},
        time::{SystemTime, UNIX_EPOCH},
    };
    let mut k = Kernel::new(4);
    let rights = Rights::FIRE | Rights::RUN | Rights::RENEW;
    let limits = Limits {
        concurrency: 2.try_into().unwrap(),
        pending_per_trigger: 4.try_into().unwrap(),
        default: Policy::Ordered,
        rights,
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("hr-entry-{}-{nanos}", std::process::id()));
    let _cleanup = Cleanup(dir.clone());
    let source = include_str!("workers/entries.rs").to_owned();
    let prepared = prepare_trusted(
        Submission {
            language: Language::Rust,
            source,
            requested: limits,
        },
        limits,
        Runtime::TrustedLowIntegrity,
        &dir,
    )?
    .join()
    .unwrap()?;
    let mut worker = prepared.activate(&mut k, 17)?;
    let mut reader = BufReader::new(&mut worker.output);
    let read = k
        .export(
            17,
            "predict",
            Entry {
                rights,
                default: Policy::Parallel,
                access: Access::Concurrent(limits.concurrency),
            },
        )
        .unwrap();
    let reset = k
        .export(
            17,
            "reset",
            Entry {
                rights,
                default: Policy::Ordered,
                access: Access::Exclusive,
            },
        )
        .unwrap();
    let rule = |target| Trigger {
        target,
        source: Source::Signal,
        policy: None,
        expires_us: u64::MAX,
        max_fires: 20.try_into().unwrap(),
    };
    let p = k.register_trigger(0, rights, rule(read)).unwrap();
    let r = k.register_trigger(1, rights, rule(reset)).unwrap();
    let user = k.register(2, Rights::ALL).unwrap();
    let admin = k.register(3, Rights::ALL).unwrap();
    k.set_call_grant(user, read, true);
    k.set_call_grant(admin, reset, true);
    let a = k.dispatch(user).unwrap();
    let b = k.dispatch(admin).unwrap();
    assert!(
        k.call(&a, r, json!(99), 0, |_, _| true, || panic!())
            .is_none()
    );
    println!("Caller A: reset denied before dispatch");
    for (caller, h, arg, expected) in [(&a, p, 7, 7), (&b, r, 10, 0), (&a, p, 7, 17)] {
        let (t, reply) = k
            .call(caller, h, json!(arg), 1, |_, _| true, || panic!())
            .unwrap();
        k.enqueue_program(Invocation { turn: t, event: 0 }).unwrap();
        let mut run = k.next_program(17, 1, |_| panic!()).unwrap();
        let name = k.entry_name(run.turn.target()).unwrap().to_owned();
        let n = run.turn.arguments().unwrap().as_i64().unwrap();
        writeln!(worker.input, "{name} {n}")?;
        worker.input.flush()?;
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let result = line.trim().parse::<i32>().unwrap();
        assert!(k.reply(&mut run.turn, json!(result)));
        k.finish(run.turn, Decision::Renew);
        assert_eq!(reply.poll(&k, caller), Poll::Returned(json!(expected)));
        println!("P17.{name}({n}) -> {result}");
    }
    k.finish(a, Decision::Renew);
    k.finish(b, Decision::Renew);
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("entry_probe requires Windows");
    std::process::exit(2);
}
