//! W7.5 / W4.7: ProgramCtx frame reads are resource accesses. They require the
//! live VIEW right and stay inside the capture feeds the round's configuration
//! declares. Regression for the two defects reported by the W4 verifier.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{
            ExternalSpec, FeedSpec, FeedWindow, LatestWindow, ProgramRef, RenewMode,
            SourceKind, TargetKind,
        },
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, scene},
    },
    media::frame::StoredFrame,
    programs::{Limits, Policy},
    roi::Roi,
    triggers::Event,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

const NOW: u64 = 1_000_000;

#[derive(Debug, Clone)]
struct Probe {
    latest: Option<StoredFrame>,
    crop: Option<StoredFrame>,
}

fn source_frame() -> StoredFrame {
    let (width, height) = (128u32, 96u32);
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    for y in 0..height {
        for x in 0..width {
            let at = (y as usize * width as usize + x as usize) * 4;
            pixels[at..at + 4].copy_from_slice(&[x as u8, y as u8, 7, 255]);
        }
    }
    StoredFrame {
        id: 5,
        width,
        height,
        pixels,
        encoded: false,
        captured_us: NOW,
        sequence: 1,
        scene: 1,
        geometry: Roi::new(0, 0, width, height).unwrap(),
    }
}

fn probe_once(view: bool, feeds: Vec<FeedSpec>, requested: Roi) -> Probe {
    let log: Arc<Mutex<Vec<Probe>>> = Arc::new(Mutex::new(Vec::new()));
    let body_log = log.clone();
    let mut registry = ProgramRegistry::new();
    registry.install(
        ProgramSpec::new(
            41,
            Limits {
                concurrency: 2.try_into().unwrap(),
                pending_per_trigger: 4.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "probe".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                let latest = ctx.latest_frame().map(|frame| (*frame).clone());
                let crop = ctx.frame_roi(requested);
                body_log.lock().unwrap().push(Probe { latest, crop });
                ctx.reply(json!({"ok": true}));
                Ok(())
            })),
        }),
    );
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.concurrency.slots = 16;
    let mut deps = HostDeps::new(device);
    deps.programs = registry;
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    let mut host = Host::new(config, deps);
    // A program can run before the device's first scene reply. In that case
    // even a reader with VIEW must reject an epoch-1 frame. Share the step
    // budget with the probe and keep its manual clock fixed until ready.
    let mut steps = 0..500;
    for _ in steps.by_ref() {
        host.step(NOW);
        if host.scene().observed {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(host.scene().observed, "the device reported its initial scene");
    let frame = Arc::new(source_frame());
    assert_eq!(host.scene().epoch, frame.scene);
    let generation = host.scene().generation;
    host.frames().publish_in_scene(frame.clone(), generation);

    let mut trigger = TriggerConfig::default();
    trigger.source.kind = SourceKind::External;
    trigger.source.external = Some(ExternalSpec {
        channel: "probe".to_owned(),
    });
    trigger.target.kind = TargetKind::Program;
    trigger.target.program = Some(ProgramRef {
        id: 41,
        version: None,
        function: "probe".to_owned(),
    });
    trigger.target.policy = hyperreactor_kernel::contract::config::Policy::Ordered;
    trigger.lifecycle.renew_mode = RenewMode::Auto;
    trigger.limits.expires_at_us = Some(u64::MAX / 2);
    trigger.capture.feeds = feeds;
    let rights = if view {
        Rights::ALL
    } else {
        Rights::FIRE | Rights::COMMIT | Rights::RENEW | Rights::RUN
    };
    let _handle: Handle = host
        .register(0, Ring::Reactor, rights, Arc::new(trigger), NOW)
        .expect("the probe Trigger registers");
    host.deliver(
        Event::ExternalChannel {
            channel: "probe".to_owned(),
        },
        NOW + 1,
    );
    for _ in steps {
        // W4's continuous pre-roll also feeds the host FrameStore from the
        // synthetic device. Keep this ProgramCtx/frame-authority fixture
        // deterministic: the known synthetic 128x96 frame is latest at every
        // host step, independent of which capture thread published last.
        host.frames().publish_in_scene(frame.clone(), generation);
        let now = clock.advance(1_000);
        host.step(now);
        if !log.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let probes = log.lock().unwrap();
    probes.first().cloned().expect("the probe program ran")
}

fn within(outer: Roi, inner: Roi) -> bool {
    let (ox, oy) = outer.desktop(0, 0).unwrap();
    let (ow, oh) = outer.dimensions();
    let (ix, iy) = inner.desktop(0, 0).unwrap();
    let (iw, ih) = inner.dimensions();
    i64::from(ox) <= i64::from(ix)
        && i64::from(oy) <= i64::from(iy)
        && i64::from(ox) + i64::from(ow) >= i64::from(ix) + i64::from(iw)
        && i64::from(oy) + i64::from(oh) >= i64::from(iy) + i64::from(ih)
}

#[test]
fn a_program_without_view_reads_no_latest_frame_and_crops_nothing() {
    let probe = probe_once(false, Vec::new(), Roi::new(0, 0, 32, 32).unwrap());
    assert!(probe.latest.is_none(), "no VIEW means no latest frame");
    assert!(probe.crop.is_none(), "no VIEW means no crop either");
}

#[test]
fn a_program_with_view_and_no_capture_feed_reads_the_whole_latest_frame() {
    let inside = Roi::new(0, 0, 32, 32).unwrap();
    let probe = probe_once(true, Vec::new(), inside);
    let latest = probe.latest.expect("VIEW reads the latest published frame");
    assert_eq!((latest.width, latest.height), (128, 96));
    let crop = probe.crop.expect("VIEW may crop inside the latest frame");
    assert_eq!(crop.geometry, inside);
    assert_eq!((crop.width, crop.height), (32, 32));
    for y in 0..32usize {
        assert_eq!(
            &crop.pixels[y * 32 * 4..(y + 1) * 32 * 4],
            &latest.pixels[y * 128 * 4..y * 128 * 4 + 32 * 4]
        );
    }
}

#[test]
fn a_program_declared_over_a_small_roi_reads_only_that_region() {
    let authorized = Roi::new(0, 0, 32, 32).unwrap();
    let outside = Roi::new(96, 64, 32, 32).unwrap();
    let feed = FeedSpec {
        id: 5,
        roi: Some(hyperreactor_kernel::contract::config::Roi {
            x: 0,
            y: 0,
            w: 32,
            h: 32,
        }),
        window: FeedWindow {
            latest: Some(LatestWindow {
                count: 1,
                max_age_ms: 1_000,
            }),
            ..FeedWindow::default()
        },
        ..FeedSpec::default()
    };
    let probe = probe_once(true, vec![feed], outside);
    let latest = probe.latest.expect("VIEW reads its declared region");
    assert!(
        within(authorized, latest.geometry),
        "latest_frame must not expose the full viewport: {:?}",
        latest.geometry
    );
    assert_eq!(latest.geometry, authorized);
    assert_eq!((latest.width, latest.height), (32, 32));
    assert!(probe.crop.is_none(), "a crop outside the declared region is refused");
    assert!(
        !probe
            .crop
            .as_ref()
            .is_some_and(|frame| !within(authorized, frame.geometry))
    );
}
