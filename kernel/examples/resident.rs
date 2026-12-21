//! Limited to synthetic renewal. No hardware permissions, no user data.
use hyperreactor_kernel::{
    Kernel, Rights,
    admission::Limits,
    harness::{Harness, schema},
    inference::Protocol,
    prompt::{Block, CachePoint},
    resident::{DeepSeek, Resident},
    triggers::*,
};
use std::io::{self, BufRead, IsTerminal};
fn main() {
    let once = std::env::args().any(|a| a == "--once");
    #[cfg(feature = "sqlite")]
    let writer = std::env::var_os("HYPERREACT_HISTORY").map(|path| {
        use hyperreactor_kernel::history::{Archive, Writer};
        Writer::start(
            Archive::open(path).expect("cannot open history archive"),
            64,
        )
    });
    #[cfg(feature = "sqlite")]
    let mut unqueued = None;
    let key = std::env::var("DEEPSEEK_API_KEY").unwrap_or_else(|_| {
        if io::stdin().is_terminal() {
            eprintln!("Set DEEPSEEK_API_KEY or use a private stdin pipe.");
            std::process::exit(2)
        }
        let mut line = String::new();
        io::stdin().read_line(&mut line).unwrap();
        line
    });
    if key.trim().is_empty() {
        std::process::exit(2)
    }
    let mut k = Kernel::with_limits(
        1,
        Limits {
            base_rpm: 20,
            hard_rpm: 20,
            voice_rpm: 0,
            concurrency: 2,
            voice_slots: 0,
        },
    )
    .unwrap();
    let h = k
        .register_trigger(
            0,
            Rights::FIRE | Rights::RENEW | Rights::COMMIT,
            Trigger {
                target: Target::Llm,
                source: Source::External,
                policy: None,
                max_fires: if once { 1 } else { 100 }.try_into().unwrap(),
                expires_us: 3_600_000_000,
            },
        )
        .unwrap();
    let point = CachePoint::committed(vec![], vec![schema()], Protocol::Functions).unwrap();
    assert!(k.bind_prompt(
        h,
        point,
        vec![Block::Text(
            "Synthetic test. Call tg exactly once with cmd +. No other output.".into()
        )]
    ));
    let (runner, control) = Resident::new(Harness::new(k), DeepSeek::new(&key), 2);
    drop(key);
    if once {
        control.trigger(h);
    } else {
        println!("Ready. Enter run or quit.");
        let c = control.clone();
        std::thread::spawn(move || {
            for line in io::stdin().lock().lines().map_while(Result::ok) {
                match line.trim() {
                    "run" => {
                        c.trigger(h);
                    }
                    "quit" => break,
                    _ => {}
                }
            }
            c.stop();
        });
    }
    let mut ok = false;
    runner.run(|e| {
        let result = match e.result {
            Ok(cp) => {
                #[cfg(feature = "sqlite")]
                if let Some(w) = &writer
                    && let Err(e) = w.enqueue(cp.clone())
                {
                    unqueued = Some(e);
                    control.stop();
                }
                ok = e.tg_us.is_some()
                    && cp
                        .items()
                        .any(|v| v["type"] == "function_call_output" && v["output"] == "true");
                if ok {
                    "renewed".to_owned()
                } else {
                    "no renewal".to_owned()
                }
            }
            Err(err) => err,
        };
        println!(
            "result={result} first_us={:?} tg_us={:?} elapsed_us={}",
            e.first_us, e.tg_us, e.elapsed_us
        );
        if once {
            control.stop();
        }
    });
    #[cfg(feature = "sqlite")]
    if let Some(w) = writer {
        let result = w.finish();
        if unqueued.is_some() || result.is_err() {
            eprintln!("History archive failed or full. Not all checkpoints saved.");
            std::process::exit(3)
        }
    }
    if once && !ok {
        std::process::exit(1)
    }
}
