use hyperreactor_kernel::{
    Rights,
    programs::{Limits, Policy},
};

pub fn limits() -> Limits {
    Limits {
        concurrency: 4.try_into().unwrap(),
        pending_per_trigger: 8.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::ALL,
    }
}
