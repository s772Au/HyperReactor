//! Real timers, kernel, request assembly and history. Provider responses are fixtures.
use hyperreactor_kernel::{
    Kernel, Rights,
    admission::Limits,
    harness::{Harness, schema},
    inference::Protocol,
    prompt::{Block, CachePoint},
    timing::Window,
    triggers::{Source, Target, Trigger},
};
use serde_json::json;
use std::time::{Duration, Instant};

fn main() {
    let mut k = Kernel::with_limits(
        4,
        Limits {
            base_rpm: 700,
            hard_rpm: 700,
            voice_rpm: 0,
            concurrency: 4,
            voice_slots: 0,
        },
    )
    .unwrap();
    let root = CachePoint::committed(
        vec![json!({"role":"system","content":"demo"})],
        vec![schema()],
        Protocol::Functions,
    )
    .unwrap();
    let h = k
        .register_in_ring(
            hyperreactor_kernel::Ring::System,
            0,
            Rights::ALL,
            Trigger {
                target: Target::Llm,
                source: Source::Once { at_us: 0 },
                expires_us: 10_000_000,
                max_fires: 3.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    use hyperreactor_kernel::prompt::{Feed, Kind, Sample};
    let phase = Feed {
        id: 1,
        kind: Kind::Text,
        pre_roll_us: 0,
    };
    assert!(k.bind_prompt(h, root, vec![Block::Feed(phase)]));
    let mut runtime = Harness::new(k);
    runtime.allow(h, h, "new").unwrap();
    let mut stats = Window::new(8);
    let start = Instant::now();
    let now = || start.elapsed().as_micros() as u64;
    let mut history = vec![];
    while let Some(deadline) = runtime.deadline() {
        std::thread::sleep(Duration::from_micros(deadline.saturating_sub(now())));
        for t in runtime.ready(now(), |_| true).unwrap() {
            let request = runtime
                .kernel()
                .responses_request(&t, now(), stats.snapshot(), |f| {
                    (f == phase).then(|| {
                        Sample::Text(if t.is_grace() {
                            "Grace: inspect only".into()
                        } else {
                            "start".into()
                        })
                    })
                })
                .unwrap();
            let suffix = request["input"][1].clone();
            let cmd = if t.is_grace() {
                "list"
            } else if t.source() == h {
                // Give the child a finite lifetime of its own. Renewing a turn
                // does not increase the number of admitted firings.
                r#"new T1 {"ms":100,"text":"sample","limits":{"max_fires":3,"budget":{"rpm_class":"reserved"}}}"#
            } else {
                "+"
            };
            let s = runtime.kernel_mut().open_stream(t, now()).unwrap();
            let args = json!({"cmd":cmd}).to_string();
            runtime.kernel_mut().close_stream(s, now()).unwrap();
            let mut t = runtime
                .kernel_mut()
                .collect_stream(s, &mut stats)
                .unwrap()
                .unwrap();
            let result = runtime.tg_call(&mut t, &args, now()).unwrap();
            let call = format!("demo-{}", history.len());
            let branch=runtime.kernel_mut().commit_branch(&mut t,vec![suffix.clone(),
                json!({"type":"function_call","name":"tg","arguments":args,"call_id":call}),
                json!({"type":"function_call_output","call_id":call,"output":result.to_string()})]).unwrap();
            history.push(branch);
            println!(
                "{}us {} -> {} => {} {:?}",
                now(),
                suffix["content"][0]["text"],
                cmd,
                result,
                runtime.finish(t)
            );
        }
    }
    assert_eq!(history.len(), 5);
    println!("{} independent branches", history.len());
}
