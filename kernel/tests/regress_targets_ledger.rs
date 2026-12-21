//! The any-click ledger must stay usable after more consumed identities than its
//! capacity. A hard stop would disable any-click for the rest of the process.
use hyperreactor_kernel::{
    Decision, Kernel, Rights,
    roi::Roi,
    targets::{Candidate, TargetSet},
    tools::{Status, Submission},
    tracking::Identity,
    triggers::*,
};

const BATCH: u64 = 256;
const CAPACITY: u64 = 65536;

fn item(object: u64) -> Candidate {
    Candidate {
        id: Identity {
            namespace: 1,
            object,
            generation: 1,
        },
        bounds: Roi::new(4, 1, 1, 1).unwrap(),
    }
}

#[test]
fn any_click_survives_more_identities_than_the_ledger_holds() {
    let mut k = Kernel::new(1);
    let h = k
        .register_trigger(
            0,
            Rights::ALL,
            Trigger {
                target: Target::Program(90),
                source: Source::External,
                expires_us: u64::MAX,
                max_fires: u32::MAX.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    let set = TargetSet::new(Roi::new(0, 0, 100, 100).unwrap(), 1_000_000);
    let mut version = 0u64;
    let mut consumed = 0u64;
    while consumed <= CAPACITY + BATCH {
        version += 1;
        let now = version;
        let items = (0..BATCH).map(|i| item(consumed + i)).collect();
        assert!(set.publish(version, now, items));
        for _ in 0..BATCH {
            let t = k.trigger(h, Event::External, now, || panic!()).unwrap();
            let s = k
                .program_any_click(t, &set.grant(h), now, |_, _| true)
                .unwrap();
            let (_, status) = k
                .dispatch_next(|| now, |_, _, _| Submission::Complete)
                .unwrap()
                .unwrap_or_else(|| panic!("click {consumed} was never reserved"));
            assert_eq!(status, Status::Success, "click {consumed} was refused");
            assert_eq!(
                k.collect_program(s, Decision::Renew).unwrap().0,
                Status::Success,
                "click {consumed} did not complete"
            );
            consumed += 1;
        }
    }
    assert!(consumed > CAPACITY);
}
