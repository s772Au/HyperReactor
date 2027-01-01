//! Multiple models sharing an accelerator. No real endpoint is involved.
use hyperreactor_kernel::transport::{
    CancelToken, DispatchRequest, EventSink, ModelCapabilities, ModelCapacity, ModelRequest,
    ModelRoute, ModelRouter, ModelTransport, ProviderConfig, TransportEvent,
};
use std::{
    sync::{Arc, Barrier, Mutex},
    thread,
};

#[derive(Default)]
struct Held(Mutex<Vec<(CancelToken, EventSink)>>);

impl ModelTransport for Held {
    fn stream_into(&self, _: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.0.lock().unwrap().push((cancel, sink));
    }
    fn supports_shared_dispatch(&self, _: &str, _: &str) -> bool {
        true
    }
    fn sends_tools(&self, _: &str, _: &str) -> Option<bool> {
        Some(false)
    }
}

fn route(name: &str, endpoint: Arc<dyn ModelTransport + Send + Sync>) -> ModelRoute {
    let provider = ProviderConfig {
        name: name.into(),
        endpoint: "record-only".into(),
        models: None,
        ..ProviderConfig::deepseek_official()
    };
    ModelRoute::new(provider, ModelCapabilities::text_only(), endpoint)
}
fn request(provider: &str) -> ModelRequest {
    ModelRequest::text("test-model", provider, "test")
}
fn cap(n: usize) -> ModelCapacity {
    ModelCapacity::new(n.try_into().unwrap())
}

#[test]
fn separate_model_and_accelerator_bounds_survive_cancellation_and_clones() {
    let gpu = cap(1);
    let m1 = cap(1);
    let m2 = cap(2);
    let slow = Arc::new(Held::default());
    let fast = Arc::new(Held::default());
    let a = ModelRouter::with_capacities(vec![(
        route("one", slow.clone()),
        vec![m1.clone(), gpu.clone(), gpu.clone()],
    )]);
    let b = ModelRouter::with_capacities(vec![
        (route("two", slow.clone()), vec![m2.clone(), gpu.clone()]),
        (route("cpu", fast.clone()), vec![m2.clone()]),
    ]);
    assert!(a.supports_shared_dispatch("one", "test-model"));
    assert_eq!(a.sends_tools("one", "test-model"), Some(false));
    let token = CancelToken::new();
    let pending = a.stream(request("one"), token.clone());
    assert_eq!((m1.active(), gpu.active()), (1, 1));
    token.cancel();
    drop(pending);
    assert!(!token.is_acknowledged());
    // A logical cancellation alone must not let the next worker onto the GPU.
    let next = CancelToken::new();
    let rx = b.stream(request("two"), next.clone());
    assert!(
        matches!(rx.recv().unwrap(),TransportEvent::Failed {error} if error.contains("capacity exhausted"))
    );
    assert!(next.is_acknowledged());
    assert_eq!((m2.active(), gpu.refused()), (0, 1));
    assert_eq!(slow.0.lock().unwrap().len(), 1);
    let _cpu = b.stream(request("cpu"), CancelToken::new());
    assert_eq!(fast.0.lock().unwrap().len(), 1);
    let (cancel, producer) = slow.0.lock().unwrap().pop().unwrap();
    let last = producer.clone();
    cancel.acknowledge();
    drop(producer);
    assert_eq!(gpu.active(), 1);
    drop(last);
    assert_eq!((gpu.active(), m1.active()), (0, 0));
    let _gpu_request = b.stream(request("two"), CancelToken::new());
    assert_eq!((gpu.active(), m2.active()), (1, 2));
    slow.0.lock().unwrap().clear();
    fast.0.lock().unwrap().clear();
    assert_eq!((gpu.active(), m2.active()), (0, 0));
}

#[test]
fn reservation_refusal_and_abandoned_preflight_return_every_permit() {
    let outer = cap(1);
    let inner = cap(1);
    let endpoint = Arc::new(Held::default());
    let nested = Arc::new(ModelRouter::with_capacities(vec![(
        route("one", endpoint.clone()),
        vec![inner.clone()],
    )]));
    let router =
        ModelRouter::with_capacities(vec![(route("one", nested.clone()), vec![outer.clone()])]);
    let _held = nested.stream(request("one"), CancelToken::new());
    let mut pending: DispatchRequest = request("one").into();
    router
        .check_request(&ModelRequest::text("test-model", "one", "test"))
        .unwrap();
    assert!(router.reserve_dispatch(&mut pending).is_err());
    assert_eq!((outer.active(), inner.active()), (0, 1));
    endpoint.0.lock().unwrap().clear();
    router.reserve_dispatch(&mut pending).unwrap();
    assert_eq!((outer.active(), inner.active()), (1, 1));
    drop(pending);
    assert_eq!((outer.active(), inner.active()), (0, 0));

    let (sink, _rx, _, _) = EventSink::new(|| {});
    let mut pending: DispatchRequest = request("one").into();
    router.reserve_dispatch(&mut pending).unwrap();
    router.stream_dispatch(pending, CancelToken::new(), sink);
    assert_eq!(endpoint.0.lock().unwrap().len(), 1);
    assert_eq!((outer.active(), inner.active()), (1, 1));
    endpoint.0.lock().unwrap().clear();
    assert_eq!((outer.active(), inner.active()), (0, 0));
}

#[test]
fn racing_senders_share_an_exact_ceiling_without_a_wait_queue() {
    let capacity = cap(3);
    let endpoint = Arc::new(Held::default());
    let router = ModelRouter::with_capacities(vec![(
        route("one", endpoint.clone()),
        vec![capacity.clone()],
    )]);
    let start = Barrier::new(24);
    thread::scope(|scope| {
        for _ in 0..24 {
            scope.spawn(|| {
                start.wait();
                let _rx = router.stream(request("one"), CancelToken::new());
            });
        }
    });
    assert_eq!(endpoint.0.lock().unwrap().len(), 3);
    assert_eq!((capacity.active(), capacity.refused()), (3, 21));
    endpoint.0.lock().unwrap().clear();
    assert_eq!(capacity.active(), 0);
}

// One Host per independently controlled device. Neither needs to drive the
// other Host to complete local effects. The two GPU routes share one pool.
mod devices {
    use super::*;
    use hyperreactor_kernel::{
        Rights, Ring,
        contract::{
            TriggerConfig,
            config::{
                BlockKind, BlockSpec, ExternalSpec, Policy, ProgramRef, Protocol, RenewMode,
                SourceKind, TargetKind,
            },
        },
        entries::Access,
        host::{
            Host, HostDeps, ManualClock,
            config::{AdmissionConfig, HostConfig},
            program::{Body, EntrySpec, ProgramCtx, ProgramSpec},
            testing::{ActScript, RecordingDevice},
        },
        obs::EventKind,
        programs::{Limits, Policy as ProgramPolicy},
        tools::{Action, Status},
        triggers::Event,
    };
    use std::time::{Duration, Instant};
    const BASE: u64 = 1_000_000;
    const BRANCHES: usize = 64;

    fn config(channel: &str) -> TriggerConfig {
        let mut c = TriggerConfig::default();
        c.source.kind = SourceKind::External;
        c.source.external = Some(ExternalSpec {
            channel: channel.into(),
        });
        c.limits.expires_at_us = Some(99_000_000);
        c.lifecycle.renew_mode = RenewMode::Auto;
        c
    }
    fn event(channel: &str) -> Event {
        Event::ExternalChannel {
            channel: channel.into(),
        }
    }

    struct Session {
        host: Host,
        clock: Arc<ManualClock>,
        device: Arc<RecordingDevice>,
        now: u64,
    }
    impl Session {
        fn new(router: Arc<ModelRouter>, route: &str) -> Self {
            let clock = Arc::new(ManualClock::new(BASE));
            let device = Arc::new(RecordingDevice::default());
            device.hold_acts(true);
            let mut deps = HostDeps::new(device.clone());
            deps.clock = clock.clone();
            deps.model = Some(router);
            let rights = Rights::FIRE | Rights::RUN | Rights::HID | Rights::RENEW;
            let limits = Limits {
                concurrency: 2.try_into().unwrap(),
                pending_per_trigger: 8.try_into().unwrap(),
                default: ProgramPolicy::Ordered,
                rights,
            };
            let entry = EntrySpec {
                name: "point".into(),
                access: Access::Exclusive,
                default: ProgramPolicy::Ordered,
                rights,
                body: Body::Thread(Arc::new(|ctx: &mut ProgramCtx| {
                    match ctx.act(Action::Move {
                        x: 12,
                        y: 7,
                        restore: false,
                    }) {
                        Ok(Status::Success) => Ok(()),
                        result => Err(format!("bad receipt {result:?}")),
                    }
                })),
            };
            assert!(
                deps.programs
                    .install(ProgramSpec::new(17, limits).entry(entry))
            );
            let mut cfg = HostConfig::default();
            cfg.tools.enabled = false;
            cfg.concurrency.slots = BRANCHES + 2;
            cfg.concurrency.admission = Some(AdmissionConfig {
                base_rpm: 4096,
                hard_rpm: 4096,
                voice_rpm: 0,
                voice_slots: 0,
                concurrency: BRANCHES + 1,
            });
            let mut host = Host::new(cfg, deps);
            host.set_model_batch_limit(std::num::NonZeroUsize::new(8));
            let model_rights = Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::INFERENCE;
            for i in 0..=BRANCHES {
                let extra = i == BRANCHES;
                let mut c = config(if extra { "extra" } else { "jobs" });
                c.target.kind = TargetKind::Llm;
                c.inference.protocol = Protocol::Functions;
                c.inference.provider = Some(if extra { "gpu-b" } else { route }.into());
                c.inference.model = Some("test-model".into());
                c.input.blocks = vec![BlockSpec {
                    kind: BlockKind::Text,
                    text: format!("task {i}"),
                    ..Default::default()
                }];
                c.context.follow = false;
                host.register(i, Ring::Supervisor, model_rights, Arc::new(c), BASE)
                    .unwrap();
            }
            let mut c = config("local");
            c.target.kind = TargetKind::Program;
            c.target.program = Some(ProgramRef {
                id: 17,
                version: None,
                function: "point".into(),
            });
            c.target.policy = Policy::Ordered;
            c.schedule.max_inflight = Some(2);
            host.register(BRANCHES + 1, Ring::Reactor, rights, Arc::new(c), BASE)
                .unwrap();
            let mut session = Self {
                host,
                clock,
                device,
                now: BASE,
            };
            session.advance_until(|s| s.host.scene().observed);
            session
        }
        fn advance_until(&mut self, done: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !done(self) {
                assert!(
                    Instant::now() < deadline,
                    "unsettled sessions: {} rounds, {} held actions",
                    self.host.rounds().len(),
                    self.device.held()
                );
                self.now += 10;
                self.clock.set(self.now);
                self.host.step(self.now);
                thread::yield_now();
            }
        }
        /// Deterministic progress counter for fanout regressions. The bound is
        /// on Host steps, rather than wall-clock time, so a busy CI worker
        /// cannot turn a healthy scheduling path into a flaky failure.
        fn advance_until_count(&mut self, done: impl Fn(&Self) -> bool) -> usize {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut steps = 0;
            while !done(self) {
                assert!(
                    Instant::now() < deadline,
                    "unsettled sessions: {} rounds, {} held actions",
                    self.host.rounds().len(),
                    self.device.held()
                );
                assert!(steps < 4096, "fanout did not make progress within 4096 Host steps");
                self.now += 10;
                self.clock.set(self.now);
                self.host.step(self.now);
                steps += 1;
                thread::yield_now();
            }
            steps
        }
        fn deliver(&mut self, name: &str) -> usize {
            self.host.deliver(event(name), self.now)
        }
        fn release_action(&mut self) {
            self.advance_until(|s| s.device.held() == 1);
            let ticket = self.device.held_tickets()[0];
            assert!(self.device.answer_held(ticket, ActScript::applied()));
        }
    }

    fn complete(endpoint: &Held, expected: usize) {
        let pending = std::mem::take(&mut *endpoint.0.lock().unwrap());
        assert_eq!(pending.len(), expected);
        for (token, sink) in pending {
            assert!(!token.is_cancelled());
            assert!(sink.send(TransportEvent::TextDelta("done".into())));
            assert!(sink.send(TransportEvent::Completed { usage: None }));
            token.acknowledge();
        }
    }

    #[test]
    fn two_devices_progress_independently_while_two_models_share_a_full_gpu() {
        let gpu = cap(BRANCHES);
        let cpu = cap(BRANCHES);
        let blocked = Arc::new(Held::default());
        let peer = Arc::new(Held::default());
        let fast = Arc::new(Held::default());
        let router = Arc::new(ModelRouter::with_capacities(vec![
            (route("gpu-a", blocked.clone()), vec![gpu.clone()]),
            (route("gpu-b", peer.clone()), vec![gpu.clone()]),
            (route("cpu", fast.clone()), vec![cpu.clone()]),
        ]));
        let mut a = Session::new(router.clone(), "gpu-a");
        let mut b = Session::new(router, "cpu");
        assert_eq!(a.deliver("jobs"), BRANCHES);
        assert_eq!(a.deliver("local"), 1);
        a.advance_until(|s| s.device.held() == 1);
        let ticket = a.device.held_tickets()[0];
        let (started, results) = b.host.deliver_with_model_text(event("jobs"), b.now);
        assert_eq!(started, BRANCHES);
        assert_eq!((gpu.active(), cpu.active()), (BRANCHES, BRANCHES));
        // Admission accepted the logical turn. No request crossed the
        // physical boundary, no stream remains and the abort is observable.
        let (started, mut refused) = b.host.deliver_with_model_text(event("extra"), b.now);
        assert_eq!(started, 1);
        let refused = refused.pop().unwrap();
        assert!(matches!(
            refused.result.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        assert!(b.host.bus().snapshot(0).iter().any(|e| {
            e.kind == EventKind::RoundAborted
                && e.round == Some(refused.round.get())
                && e.data["reason"]
                    .as_str()
                    .unwrap()
                    .contains("capacity exhausted")
        }));
        assert_eq!(b.host.kernel().admission_inflight(), BRANCHES);
        assert!(peer.0.lock().unwrap().is_empty());
        assert_eq!(b.deliver("local"), 1);
        assert_eq!(b.deliver("local"), 1);
        complete(&fast, BRANCHES);
        b.release_action();
        b.release_action();
        b.advance_until(|s| s.host.rounds().is_empty() && !s.host.programs_busy());
        assert_eq!(results.len(), BRANCHES);
        for result in results {
            assert_eq!(result.result.try_recv().unwrap().unwrap(), "done");
        }
        let log = b.host.bus().snapshot(0);
        let seq = |kind: EventKind| {
            log.iter()
                .filter(|e| e.kind == kind)
                .map(|e| e.seq)
                .collect::<Vec<_>>()
        };
        let start = seq(EventKind::ProgramStarted);
        let finish = seq(EventKind::ProgramFinished);
        assert_eq!(
            (
                start.len(),
                finish.len(),
                seq(EventKind::EffectApplied).len()
            ),
            (2, 2, 2)
        );
        assert!(finish[0] < start[1]);
        assert_eq!(a.device.held_tickets(), [ticket]);
        assert_eq!(b.device.acts().len(), 2);
        a.release_action();
        a.advance_until(|s| !s.host.programs_busy());
        assert_eq!(a.device.acts().len(), 1);
        a.host.estop("independent stop");
        assert_eq!(a.host.kernel().admission_inflight(), 0);
        assert_eq!(gpu.active(), BRANCHES);
        assert!(!b.host.is_estopped());
        let held = std::mem::take(&mut *blocked.0.lock().unwrap());
        assert_eq!(held.len(), BRANCHES);
        for (token, sink) in held {
            assert!(token.is_cancelled());
            token.acknowledge();
            drop(sink);
        }
        assert_eq!(gpu.active(), 0);
        assert_eq!(b.deliver("extra"), 1);
        complete(&peer, 1);
        b.advance_until(|s| s.host.rounds().is_empty());
        for s in [&mut a, &mut b] {
            assert_eq!(s.host.bridge().outstanding(), 0);
            assert_eq!(s.host.normal_model_payload_reserved(), 0);
            assert_eq!(s.host.kernel().admission_inflight(), 0);
            s.host.shutdown();
        }
        assert_eq!((gpu.active(), cpu.active(), gpu.refused()), (0, 0, 1));
    }

    #[test]
    fn two_hosts_keep_128_model_branches_progressing_on_independent_devices() {
        let gpu = cap(BRANCHES);
        let cpu = cap(BRANCHES);
        let held = Arc::new(Held::default());
        let fast = Arc::new(Held::default());
        let router = Arc::new(ModelRouter::with_capacities(vec![
            (route("gpu-a", held.clone()), vec![gpu.clone()]),
            (route("cpu", fast.clone()), vec![cpu.clone()]),
        ]));
        let mut a = Session::new(router.clone(), "gpu-a");
        let mut b = Session::new(router, "cpu");

        let benchmark_started = Instant::now();
        assert_eq!(a.deliver("jobs"), BRANCHES);
        assert_eq!(b.deliver("jobs"), BRANCHES);
        assert_eq!((gpu.active(), cpu.active()), (BRANCHES, BRANCHES));

        complete(&fast, BRANCHES);
        let steps = b.advance_until_count(|s| {
            s.host.rounds().is_empty() && s.host.kernel().admission_inflight() == 0
        });
        assert!(steps <= 256, "CPU device fanout needed {steps} Host steps");
        assert_eq!(b.host.bridge().outstanding(), 0);
        eprintln!(
            "trigger-fanout benchmark branches={} models=2 devices=2 host_steps={} elapsed_us={}",
            BRANCHES * 2,
            steps,
            benchmark_started.elapsed().as_micros()
        );

        a.host.estop("fanout regression cleanup");
        let pending = std::mem::take(&mut *held.0.lock().unwrap());
        assert_eq!(pending.len(), BRANCHES);
        for (token, sink) in pending {
            assert!(token.is_cancelled());
            token.acknowledge();
            drop(sink);
        }
        assert_eq!((gpu.active(), cpu.active()), (0, 0));
        a.host.shutdown();
        b.host.shutdown();
    }
}
