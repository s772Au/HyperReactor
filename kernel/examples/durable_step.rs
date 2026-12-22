//! Local checkpoint overhead. No model calls, real input, or network.
//! Usage: cargo run --release --example durable_step -- 32 256
//! CSV fields: triggers, history, iteration, elapsed_us, revision_delta.

use hyperreactor_kernel::{
    Rights, Ring,
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, RenewMode, SourceKind, TargetKind},
    },
    host::{
        Host, HostDeps, ManualClock,
        config::{ArchiveMode, CheckpointMode, HostConfig},
        testing::{RecordingDevice, RecordingOutput},
    },
};
use std::{sync::Arc, time::Instant};

fn main() {
    let mut args = std::env::args().skip(1);
    let count = args
        .next()
        .unwrap_or_else(|| "1".into())
        .parse::<usize>()
        .expect("Trigger count");
    let size = args
        .next()
        .unwrap_or_else(|| "0".into())
        .parse::<u32>()
        .expect("history length");
    assert!(
        (1..=32).contains(&count) && size <= 256 && args.next().is_none(),
        "usage: durable_step [triggers 1..32] [history 0..256]"
    );
    let dir = std::env::temp_dir().join(format!("hr-durable-step-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let mut cfg = HostConfig::default();
    cfg.tools.enabled = false;
    cfg.concurrency.slots = 64;
    cfg.checkpoint.mode = CheckpointMode::Durable;
    cfg.checkpoint.path = Some(dir.join("state.json").to_string_lossy().into_owned());
    cfg.archive.mode = Some(ArchiveMode::Durable);
    cfg.archive.path = Some(dir.join("archive.sqlite").to_string_lossy().into_owned());
    if size != 0 {
        // Seed the audit-only history outside the measured steps. No live
        // Trigger or pending device request is restored from this snapshot.
        use hyperreactor_kernel::checkpoint::{
            CheckpointStore, DeviceActionId, DeviceOutcome, DeviceRecord, HandleCheckpoint,
        };
        let deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        Host::try_new(cfg.clone(), deps)
            .unwrap()
            .checkpoint_now()
            .unwrap();
        let mut store = CheckpointStore::open(&dir.join("state.json")).unwrap();
        let mut cp = store.load().unwrap().unwrap().payload;
        cp.revision += 1;
        cp.pending.device_records = (1..=size)
            .map(|call| DeviceRecord {
                id: DeviceActionId {
                    session: 1,
                    stream: (1, 1),
                    call,
                },
                trigger: HandleCheckpoint {
                    kernel: 1,
                    slot: 0,
                    generation: 1,
                },
                round: Some(1),
                effect_id: call.into(),
                invocation: None,
                ticket: Some(call.into()),
                outcome: DeviceOutcome::Applied,
                at_us: 11,
            })
            .collect();
        store.save(cp).unwrap();
    }
    let device = Arc::new(RecordingDevice::default());
    let mut deps = HostDeps::new(device.clone());
    deps.clock = Arc::new(ManualClock::new(1_000_000));
    deps.output = Arc::new(RecordingOutput::new());
    let mut h = Host::try_new(cfg, deps).unwrap();
    for i in 0..count {
        let mut c = TriggerConfig::default();
        c.source.kind = SourceKind::External;
        c.source.external = Some(ExternalSpec {
            channel: format!("observe-{i}"),
        });
        c.target.kind = TargetKind::Llm;
        c.lifecycle.renew_mode = RenewMode::Auto;
        c.limits.expires_at_us = Some(500_000_000);
        c.limits.max_fires = Some(4);
        c.input.blocks = vec![BlockSpec {
            kind: BlockKind::Text,
            text: "hello".repeat(50),
            ..Default::default()
        }];
        h.register(i as _, Ring::Reactor, Rights::ALL, Arc::new(c), 1_000_000)
            .unwrap();
    }
    assert_eq!(h.device_receipts().count(), size as usize);
    for i in 0..55 {
        let before = h.checkpoint_revision();
        let t = Instant::now();
        h.step(1_001_000 + i * 1000);
        let elapsed = t.elapsed().as_micros();
        assert!(!h.checkpoint_failed());
        let diff = h.checkpoint_revision() - before;
        assert_eq!(diff, 2);
        if i >= 5 {
            println!("{count},{size},{i},{elapsed},{diff}");
        }
    }
    assert!(device.acts().is_empty());
    drop(h);
    std::fs::remove_dir_all(dir).unwrap();
}
