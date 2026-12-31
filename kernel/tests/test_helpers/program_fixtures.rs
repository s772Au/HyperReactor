use hyperreactor_kernel::{
    Kernel, Rights,
    entries::{Access, Entry},
    programs,
};

/// A program with one concurrent entry, `predict`.
pub fn install_program(k: &mut Kernel, id: u64) {
    assert!(k.install_program(
        id,
        programs::Limits {
            concurrency: 4.try_into().unwrap(),
            pending_per_trigger: 8.try_into().unwrap(),
            default: programs::Policy::Ordered,
            rights: Rights::ALL,
        }
    ));
    assert!(
        k.export(
            id,
            "predict",
            Entry {
                access: Access::Concurrent(2.try_into().unwrap()),
                default: programs::Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .is_some()
    );
}
